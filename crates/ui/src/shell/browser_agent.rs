//! Exécuteur UI du pont agent → Browser visible (spec 2026-11-24, Phase 3).
//!
//! Une seule boucle par shell : elle draine les jobs du moteur
//! (`PollBrowserJobs`) pendant qu'une surface Browser est ouverte, les exécute
//! sur la surface du panneau courant, et repousse chaque résultat
//! (`BrowserJobResult`). Pas de surface ouverte → pas de poll (zéro trafic,
//! les outils répondent alors leur erreur explicite côté moteur).

use std::time::Duration;

use komet_rpc::methods;

use crate::browser::{self, OverlayElement};

use super::Shell;

/// Intervalle de poll pendant qu'un Browser est ouvert.
const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// Attente max d'un snapshot / d'une capture, par pas de poll.
const AWAIT_TIMEOUT: Duration = Duration::from_millis(4000);
const AWAIT_STEP: Duration = Duration::from_millis(60);

/// Démarre la boucle (une seule ; appelée une fois à la création du shell —
/// la tâche vit tant que le shell vit, donc `WeakEntity` suffit).
pub(super) fn start_bridge(cx: &mut gpui::Context<Shell>) {
    cx.spawn(async move |this: gpui::WeakEntity<Shell>, cx| {
        loop {
            cx.background_executor().timer(POLL_INTERVAL).await;
            // Poll dès qu'un moteur est connecté : si un agent appelle un outil
            // browser_* alors que le panneau droit est fermé, le shell ouvre
            // automatiquement le panneau Browser et affiche le halo bleu.
            let Ok(Some(client)) = this.update(cx, |shell, cx| {
                let engine = shell.state.read(cx).engine().cloned()?;
                Some(engine.client_arc())
            }) else {
                // Shell parti (Err) ou moteur pas encore connecté (Ok(None)).
                if this.upgrade().is_none() {
                    return;
                }
                continue;
            };
            // Poll asynchrone : jamais de blocage du thread UI.
            let jobs = match client
                .call(methods::POLL_BROWSER_JOBS, serde_json::json!({}))
                .await
            {
                Ok(reply) => {
                    serde_json::from_value::<komet_engine::browser_bridge::JobsReply>(reply)
                        .map(|parsed| parsed.jobs)
                        .unwrap_or_default()
                }
                Err(_) => continue, // moteur joignable plus tard
            };
            for job in jobs {
                // Ouvre automatiquement le panneau droit et bascule sur l'onglet
                // Browser pour que l'utilisateur voie l'agent piloter la page.
                let surface = match this.update(cx, |shell, cx| {
                    shell.ensure_browser_surface_visible(cx)
                }) {
                    Ok(Some(surface)) => surface,
                    Ok(None) => continue,
                    Err(_) => return,
                };
                surface.update(cx, |surface, cx| {
                    surface.set_visible(true);
                    surface.agent_control_started(cx);
                });
                let result = execute_browser_job(&surface, &job, cx).await;
                surface.update(cx, |surface, cx| surface.agent_control_finished(cx));
                let (ok, value) = match result {
                    Ok(value) => (true, value),
                    Err(error) => (false, serde_json::json!({ "error": error })),
                };
                let frame = komet_engine::browser_bridge::BrowserJobResultFrame {
                    job_id: job.id.clone(),
                    ok,
                    value,
                };
                let _ = client
                    .call(
                        methods::BROWSER_JOB_RESULT,
                        serde_json::to_value(&frame).expect("serializable frame"),
                    )
                    .await;
            }
        }
    })
    .detach();
}

impl Shell {
    /// Ouvre le panneau droit et active (ou crée) la surface Browser du chat
    /// courant afin que l'utilisateur voie immédiatement les actions de l'agent.
    fn ensure_browser_surface_visible(
        &mut self,
        cx: &mut gpui::Context<Self>,
    ) -> Option<gpui::Entity<crate::browser::BrowserSurface>> {
        self.add_browser_surface(cx);
        let key = self.panel_key(cx);
        self.browsers.get(&key).cloned()
    }
}

/// Exécution d'un job sur la surface Browser du panneau courant. Toutes les
/// erreurs sont des messages verbatim pour l'agent.
async fn execute_browser_job(
    surface: &gpui::Entity<browser::BrowserSurface>,
    job: &komet_engine::browser_bridge::BrowserJob,
    cx: &mut gpui::AsyncApp,
) -> Result<serde_json::Value, String> {
    let tool = job.tool.as_str();
    match tool {
        "browser_open" => {
            if let Some(url) = job
                .args
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
            {
                let url = url.to_owned();
                surface.update(cx, |surface, cx| {
                    surface.agent_navigate(&url, cx).map(|_| {
                        serde_json::json!({
                            "open": true,
                            "url": surface.agent_url(),
                            "title": surface.agent_title(),
                        })
                    })
                })
            } else {
                Ok(surface.update(cx, |surface, _| {
                    serde_json::json!({
                        "open": true,
                        "url": surface.agent_url(),
                        "title": surface.agent_title(),
                    })
                }))
            }
        }
        "browser_navigate" => {
            let url = job
                .args
                .get("url")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing argument: url")?;
            surface.update(cx, |surface, cx| {
                surface
                    .agent_navigate(url, cx)
                    .map(|_| serde_json::json!({ "url": surface.agent_url() }))
            })
        }
        "browser_snapshot" => {
            // nouvelle extraction : on attend une génération plus récente
            let before = surface.update(cx, |surface, _| surface.agent_elements_seq());
            surface.update(cx, |surface, cx| surface.agent_request_elements(cx));
            wait_for(
                cx,
                surface.clone(),
                |surface| surface.agent_elements_seq() > before,
                AWAIT_TIMEOUT,
            )
            .await?;
            snapshot_value(surface, cx)
        }
        "browser_click" => {
            let uid = uid_arg(&job.args)?;
            let snapshot = snapshot_arg(&job.args);
            surface.update(cx, |surface, cx| {
                surface
                    .agent_click(uid, snapshot, cx)
                    .map(|_| serde_json::json!({ "clicked": uid }))
            })
        }
        "browser_fill" => {
            let uid = uid_arg(&job.args)?;
            let snapshot = snapshot_arg(&job.args);
            let text = job
                .args
                .get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing argument: text")?
                .to_owned();
            surface.update(cx, |surface, cx| {
                surface
                    .agent_fill(uid, &text, snapshot, cx)
                    .map(|_| serde_json::json!({ "filled": uid }))
            })
        }
        "browser_press_key" => {
            let key = job
                .args
                .get("key")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing argument: key")?
                .to_owned();
            surface.update(cx, |surface, cx| {
                surface
                    .agent_press_key(&key, cx)
                    .map(|_| serde_json::json!({ "key": key }))
            })
        }
        "browser_wait" => {
            let ms = job
                .args
                .get("ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(250)
                .min(10_000);
            cx.background_executor()
                .timer(Duration::from_millis(ms))
                .await;
            Ok(serde_json::json!({ "waited": ms }))
        }
        "browser_screenshot" => {
            let before = surface.update(cx, |surface, _| surface.agent_screenshot_seq());
            surface.update(cx, |surface, cx| surface.agent_request_screenshot(cx));
            wait_for(
                cx,
                surface.clone(),
                |surface| surface.agent_screenshot_seq() > before,
                AWAIT_TIMEOUT,
            )
            .await?;
            let path = surface.update(cx, |surface, _| surface.agent_screenshot_path());
            match path {
                Some(path) => Ok(serde_json::json!({ "path": path.display().to_string() })),
                None => Err("screenshot could not be saved".into()),
            }
        }
        "browser_console" => {
            let level = job
                .args
                .get("level")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let entries = surface.update(cx, |surface, _| surface.agent_console(level.as_deref()));
            let entries: Vec<serde_json::Value> = entries
                .into_iter()
                .rev()
                .take(100)
                .map(|(level, text)| serde_json::json!({ "level": level, "text": text }))
                .collect();
            Ok(serde_json::json!({ "entries": entries }))
        }
        "browser_annotations" => {
            let annotations = surface
                .update(cx, |surface, _| surface.agent_drain_annotations())
                .map_err(|error| error.to_string())?;
            let annotations: Vec<serde_json::Value> = annotations
                .into_iter()
                .map(|(ctx, path)| {
                    serde_json::json!({
                        "role": ctx.role,
                        "text": ctx.text,
                        "comment": ctx.comment,
                        "tag": ctx.tag,
                        "selector": ctx.selector,
                        "sourceLocation": ctx.source_location,
                        "computedStyles": ctx.computed_styles,
                        "x": ctx.x,
                        "y": ctx.y,
                        "width": ctx.width,
                        "height": ctx.height,
                        "screenshotPath": path
                            .as_ref()
                            .map(|p| p.display().to_string()),
                    })
                })
                .collect();
            Ok(serde_json::json!({ "annotations": annotations }))
        }
        other => Err(format!("unknown browser tool: {other}")),
    }
}

fn uid_arg(args: &serde_json::Value) -> Result<u32, String> {
    args.get("uid")
        .and_then(serde_json::Value::as_u64)
        .map(|uid| uid as u32)
        .ok_or_else(|| "missing argument: uid".to_string())
}

/// Génération de snapshot optionnelle passée par l'agent avec `uid` — si
/// présente et différente de l'actuelle, l'action est refusée (stale).
fn snapshot_arg(args: &serde_json::Value) -> Option<u64> {
    args.get("snapshot").and_then(serde_json::Value::as_u64)
}

/// Réponse de snapshot : URL, titre et éléments de la génération courante.
fn snapshot_value(
    surface: &gpui::Entity<browser::BrowserSurface>,
    cx: &mut gpui::AsyncApp,
) -> Result<serde_json::Value, String> {
    surface.update(cx, |surface, _| {
        let elements: Vec<serde_json::Value> = surface
            .agent_elements()
            .into_iter()
            .map(element_json)
            .collect();
        if elements.is_empty() && !surface.agent_has_page() {
            return Err("no page loaded in the visible Browser".to_string());
        }
        Ok(serde_json::json!({
            "url": surface.agent_url(),
            "title": surface.agent_title(),
            "snapshot": surface.agent_snapshot_id(),
            "elements": elements,
        }))
    })
}

fn element_json(el: OverlayElement) -> serde_json::Value {
    serde_json::json!({
        "uid": el.uid,
        "role": el.role,
        "text": el.text,
        "tag": el.tag,
        "selector": el.selector,
        "x": el.x,
        "y": el.y,
        "width": el.width,
        "height": el.height,
    })
}

/// Attend qu'un prédicat sur la surface devienne vrai (génération d'éléments,
/// séquence de capture…). Chaque étape réveille gpui pour garder la surface
/// vivante — les événements CDP arrivent par la boucle d'événements.
async fn wait_for(
    cx: &mut gpui::AsyncApp,
    surface: gpui::Entity<browser::BrowserSurface>,
    predicate: impl Fn(&browser::BrowserSurface) -> bool,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        // Le handle fort garde la surface vivante : update est infaillible.
        let done = surface.update(cx, |surface, _| predicate(surface));
        if done {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err("timed out waiting for the Browser surface to answer".into());
        }
        cx.background_executor().timer(AWAIT_STEP).await;
    }
}
