//! Follows one dispatched automation target until its session settles and
//! writes the outcome back to the automation run record.

use std::sync::Arc;
use std::time::Duration;

use komet_doc::SessionCommandStatus;
use komet_proto::automation::{AutomationTarget, AutomationTargetRunStatus};
use komet_proto::{AgentEvent, DoneStatus, SessionStatus};
use tokio::sync::broadcast::{self, error::RecvError};

use crate::AutomationService;
use crate::doc_host::DocHost;
use crate::sessions::{JournaledEvent, SessionsEngine};

/// Safety net for rejected/expired commands, which never publish a `Done`.
const COMMAND_POLL: Duration = Duration::from_secs(2);

pub(crate) struct TargetWatch {
    pub run_id: String,
    pub target: AutomationTarget,
    pub chat_id: String,
    pub command_id: String,
    /// Detail kept on the target row while running (e.g. the worktree branch).
    pub detail: Option<String>,
}

/// `live` must be subscribed before the run command is queued so a fast
/// `Done` can't slip past the monitor.
pub(crate) fn spawn(
    service: Arc<AutomationService>,
    sessions: SessionsEngine,
    doc_host: DocHost,
    watch: TargetWatch,
    live: broadcast::Receiver<JournaledEvent>,
) {
    tokio::spawn(follow(service, sessions, doc_host, watch, live));
}

async fn follow(
    service: Arc<AutomationService>,
    sessions: SessionsEngine,
    doc_host: DocHost,
    watch: TargetWatch,
    mut live: broadcast::Receiver<JournaledEvent>,
) {
    let mut statuses = sessions.watch_sessions();
    let mut poll = tokio::time::interval(COMMAND_POLL);
    let mut current = AutomationTargetRunStatus::Running;
    let settle = |status, detail: Option<String>| {
        if let Err(error) = service.settle_target(
            &watch.run_id,
            &watch.target,
            status,
            Some(watch.chat_id.clone()),
            detail,
        ) {
            tracing::debug!(run = %watch.run_id, %error, "automation run record gone");
        }
    };

    let (outcome, detail) = loop {
        tokio::select! {
            biased;
            event = live.recv() => match event {
                Ok(JournaledEvent { event: AgentEvent::Done { status, error, .. }, .. }) => {
                    break done_outcome(status, error);
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => {
                    break (
                        AutomationTargetRunStatus::Interrupted,
                        Some("session stream closed".into()),
                    );
                }
            },
            changed = statuses.changed() => {
                if changed.is_err() {
                    break (
                        AutomationTargetRunStatus::Interrupted,
                        Some("engine shutting down".into()),
                    );
                }
                let awaiting = statuses
                    .borrow_and_update()
                    .iter()
                    .any(|s| s.chat_id == watch.chat_id && s.status == SessionStatus::AwaitingInput);
                let next = if awaiting {
                    AutomationTargetRunStatus::NeedsAttention
                } else {
                    AutomationTargetRunStatus::Running
                };
                if next != current {
                    current = next;
                    let detail = if awaiting {
                        Some("Waiting for your answer in the session".into())
                    } else {
                        watch.detail.clone()
                    };
                    settle(next, detail);
                }
            }
            _ = poll.tick() => {
                // The automation (and its runs) was deleted: nothing to report to.
                if service.run(&watch.run_id).is_none() {
                    return;
                }
                if let Some(failure) = command_failure(&doc_host, &watch) {
                    break (AutomationTargetRunStatus::Failed, Some(failure));
                }
                // A lagged receiver may have dropped the Done frame; a settled
                // session with an applied command is over either way.
                if let Some(session) = sessions.session_status(&watch.chat_id)
                    && matches!(session.status, SessionStatus::Idle | SessionStatus::Errored)
                    && command_applied(&doc_host, &watch)
                {
                    break if session.status == SessionStatus::Errored {
                        (AutomationTargetRunStatus::Failed, Some("Session ended with an error".into()))
                    } else {
                        (AutomationTargetRunStatus::Succeeded, watch.detail.clone())
                    };
                }
            }
        }
    };
    let detail = match (detail, &watch.detail) {
        (Some(detail), Some(extra)) if outcome != AutomationTargetRunStatus::Succeeded => {
            Some(format!("{detail} · {extra}"))
        }
        (None, extra) => extra.clone(),
        (detail, _) => detail,
    };
    settle(outcome, detail);
}

fn done_outcome(
    status: DoneStatus,
    error: Option<String>,
) -> (AutomationTargetRunStatus, Option<String>) {
    match status {
        DoneStatus::Completed => (AutomationTargetRunStatus::Succeeded, None),
        DoneStatus::Errored => (
            AutomationTargetRunStatus::Failed,
            Some(error.unwrap_or_else(|| "The agent run failed".into())),
        ),
        DoneStatus::Interrupted => (
            AutomationTargetRunStatus::Interrupted,
            Some(error.unwrap_or_else(|| "The agent run was stopped".into())),
        ),
    }
}

fn command_status(
    doc_host: &DocHost,
    watch: &TargetWatch,
) -> Option<(SessionCommandStatus, Option<String>)> {
    let handle = doc_host.open(&watch.chat_id).ok()?;
    let commands = handle.doc().read_commands().ok()?;
    commands
        .into_iter()
        .find(|entry| entry.id == watch.command_id)
        .map(|entry| (entry.status, entry.resolution))
}

fn command_failure(doc_host: &DocHost, watch: &TargetWatch) -> Option<String> {
    match command_status(doc_host, watch)? {
        (SessionCommandStatus::Pending | SessionCommandStatus::Applied, _) => None,
        (status, resolution) => {
            Some(resolution.unwrap_or_else(|| format!("The run was not started ({status:?})")))
        }
    }
}

fn command_applied(doc_host: &DocHost, watch: &TargetWatch) -> bool {
    matches!(
        command_status(doc_host, watch),
        Some((SessionCommandStatus::Applied, _))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn done_status_maps_to_target_outcome() {
        assert_eq!(
            done_outcome(DoneStatus::Completed, None).0,
            AutomationTargetRunStatus::Succeeded
        );
        let (status, detail) = done_outcome(DoneStatus::Errored, Some("boom".into()));
        assert_eq!(status, AutomationTargetRunStatus::Failed);
        assert_eq!(detail.as_deref(), Some("boom"));
        assert_eq!(
            done_outcome(DoneStatus::Interrupted, None).0,
            AutomationTargetRunStatus::Interrupted
        );
    }
}
