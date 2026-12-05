//! Durable schedule dispatch for engine-owned automations.

use std::sync::Weak;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use komet_proto::automation::{
    Automation, AutomationRun, AutomationRunStatus, AutomationTargetRunStatus, AutomationTrigger,
};
use komet_rpc::{RpcClient, memory_client, methods};

use crate::{AutomationService, EngineCore};

#[async_trait]
pub(crate) trait AutomationDispatcher: Send + Sync {
    async fn dispatch(&self, automation_id: &str, source_id: &str) -> Result<(), String>;
}

/// Evaluate all definitions once. An occurrence is durably written before
/// dispatch, and the stable source key makes retries safe across RPC restarts.
pub(crate) async fn scheduler_tick(
    service: &AutomationService,
    now: DateTime<Utc>,
    engine_started_at: DateTime<Utc>,
    dispatcher: &dyn AutomationDispatcher,
) {
    for automation in service.automations().into_iter().filter(|a| a.enabled) {
        // Recover durable scheduled target rows first. A prior dispatch may
        // have claimed some sibling targets before the engine stopped; the
        // target claim ledger prevents those from being repeated.
        for pending in service
            .runs(Some(&automation.id), None)
            .into_iter()
            .filter(|run| {
                run.targets
                    .iter()
                    .any(|target| target.status == AutomationTargetRunStatus::Scheduled)
            })
        {
            let missed_at_start = match &automation.trigger {
                AutomationTrigger::Once { at } => {
                    *at < engine_started_at && pending.source_id == schedule_source_id(*at)
                }
                AutomationTrigger::Recurring { .. } => parse_schedule_source_id(&pending.source_id)
                    .is_some_and(|occurrence| occurrence < engine_started_at),
                AutomationTrigger::Manual | AutomationTrigger::Event { .. } => false,
            };
            if missed_at_start {
                if let Err(error) = service.mark_missed(&automation.id, &pending.source_id) {
                    tracing::warn!(automation = %automation.id, %error, "could not mark recovered schedule occurrence missed");
                }
                continue;
            }
            dispatch_occurrence(service, dispatcher, &automation, &pending.source_id).await;
        }
        match &automation.trigger {
            AutomationTrigger::Once { at } => {
                if *at > now {
                    continue;
                }
                let source_id = schedule_source_id(*at);
                if *at < engine_started_at {
                    let already_recorded = service
                        .runs(Some(&automation.id), None)
                        .into_iter()
                        .any(|run| run.source_id == source_id);
                    if !already_recorded
                        && let Err(error) = service.mark_missed(&automation.id, &source_id)
                    {
                        tracing::warn!(automation = %automation.id, %error, "could not record missed automation");
                    }
                } else {
                    dispatch_occurrence(service, dispatcher, &automation, &source_id).await;
                }
            }
            AutomationTrigger::Recurring { .. } => {
                let latest = latest_schedule_run(service, &automation);
                if latest.as_ref().is_some_and(|run| {
                    has_scheduled_targets(run)
                        || matches!(
                            run.status,
                            AutomationRunStatus::Running
                                | AutomationRunStatus::Waiting
                                | AutomationRunStatus::NeedsAttention
                        )
                }) {
                    // Keep at most one coalesced occurrence behind an active
                    // run; never accumulate a recurring backlog.
                    continue;
                }
                // A new engine skips occurrences accumulated while it was
                // offline. After a long run, intervals that elapsed during the
                // run are skipped as well.
                let cursor = latest
                    .as_ref()
                    .and_then(|run| parse_schedule_source_id(&run.source_id));
                let finished_at = latest.as_ref().and_then(|run| run.finished_at);
                let schedule_anchor = automation
                    .schedule_start_at
                    .or(cursor)
                    .unwrap_or(engine_started_at);
                // The engine-start boundary is inclusive for an occurrence
                // scheduled at that exact instant. Existing cursor/completion
                // anchors remain strict to avoid replaying settled work.
                let start_cutoff = engine_started_at
                    .checked_sub_signed(chrono::Duration::nanoseconds(1))
                    .unwrap_or(engine_started_at);
                let after = cursor
                    .into_iter()
                    .chain(finished_at)
                    .chain(automation.schedule_start_at)
                    .fold(start_cutoff, DateTime::max);
                let Some(occurrence) = automation
                    .trigger
                    .next_occurrence_after(schedule_anchor, after)
                else {
                    continue;
                };
                if occurrence <= now {
                    dispatch_occurrence(
                        service,
                        dispatcher,
                        &automation,
                        &schedule_source_id(occurrence),
                    )
                    .await;
                }
            }
            AutomationTrigger::Manual | AutomationTrigger::Event { .. } => {}
        }
    }
}

async fn dispatch_occurrence(
    service: &AutomationService,
    dispatcher: &dyn AutomationDispatcher,
    automation: &Automation,
    source_id: &str,
) {
    let run = service
        .runs(Some(&automation.id), None)
        .into_iter()
        .find(|run| run.source_id == source_id);
    let run = match run {
        Some(run) if !has_scheduled_targets(&run) => return,
        Some(run) => run,
        None => match service.request_run(&automation.id, source_id) {
            Ok(crate::RunRequestOutcome::Recorded(run))
            | Ok(crate::RunRequestOutcome::Existing(run)) => run,
            Err(error) => {
                tracing::warn!(automation = %automation.id, %error, "could not persist automation occurrence");
                return;
            }
        },
    };
    // A prior engine may have persisted this occurrence before claiming any
    // target. Re-entering dispatch is safe: per-target claims are durable.
    if !has_scheduled_targets(&run) {
        return;
    }
    if let Err(error) = dispatcher.dispatch(&automation.id, source_id).await {
        tracing::warn!(automation = %automation.id, source_id, %error, "automation schedule dispatch failed");
    }
}

fn has_scheduled_targets(run: &AutomationRun) -> bool {
    run.targets
        .iter()
        .any(|target| target.status == AutomationTargetRunStatus::Scheduled)
}

fn latest_schedule_run(
    service: &AutomationService,
    automation: &Automation,
) -> Option<AutomationRun> {
    service
        .runs(Some(&automation.id), None)
        .into_iter()
        .filter(|run| parse_schedule_source_id(&run.source_id).is_some())
        .max_by_key(|run| parse_schedule_source_id(&run.source_id))
}

fn schedule_source_id(occurrence: DateTime<Utc>) -> String {
    format!("schedule:{}", occurrence.to_rfc3339())
}

fn parse_schedule_source_id(source_id: &str) -> Option<DateTime<Utc>> {
    source_id
        .strip_prefix("schedule:")
        .and_then(|timestamp| DateTime::parse_from_rfc3339(timestamp).ok())
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

/// Runtime-owned scheduler task. Normal teardown signals it to finish its
/// current tick before joining; Drop remains a hard-abort fallback.
pub(crate) struct SchedulerHandle {
    stop_tx: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl SchedulerHandle {
    pub(crate) async fn shutdown(&mut self) {
        self.stop_tx.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    pub(crate) fn abort(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for SchedulerHandle {
    fn drop(&mut self) {
        self.abort();
    }
}

/// The selected engine owns this task. It keeps only a weak reference to the
/// core, so dropping the runtime cannot form a cycle.
pub(crate) fn spawn(core: Weak<EngineCore>) -> SchedulerHandle {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        let Some(initial_core) = core.upgrade() else {
            return;
        };
        let service = initial_core.automations.clone();
        drop(initial_core);
        let dispatcher = CoreAutomationDispatcher { core };
        run_scheduler(service, dispatcher, Utc::now(), stop_rx).await;
    });
    SchedulerHandle {
        stop_tx,
        task: Some(task),
    }
}

async fn run_scheduler<D: AutomationDispatcher + 'static>(
    service: std::sync::Arc<AutomationService>,
    dispatcher: D,
    started_at: DateTime<Utc>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow_and_update() {
                    return;
                }
            }
            _ = interval.tick() => {
                scheduler_tick(&service, Utc::now(), started_at, &dispatcher).await;
            }
        }
    }
}

struct CoreAutomationDispatcher {
    core: Weak<EngineCore>,
}

#[async_trait]
impl AutomationDispatcher for CoreAutomationDispatcher {
    async fn dispatch(&self, automation_id: &str, source_id: &str) -> Result<(), String> {
        let core = self
            .core
            .upgrade()
            .ok_or_else(|| "owning engine is shutting down".to_string())?;
        let rpc: RpcClient = memory_client(core.rpc_service());
        let _: AutomationRun = rpc
            .call_as(
                methods::RUN_AUTOMATION_NOW,
                serde_json::json!({ "id": automation_id, "sourceId": source_id }),
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{AutomationDispatcher, run_scheduler, schedule_source_id, scheduler_tick};
    use crate::AutomationService;
    use async_trait::async_trait;
    use chrono::{DateTime, TimeZone, Timelike, Utc};
    use komet_proto::{
        HarnessId,
        automation::{
            Automation, AutomationMode, AutomationRun, AutomationTarget, AutomationTargetRunStatus,
            AutomationTrigger, RecurrenceCadence,
        },
    };
    use std::sync::{Arc, Mutex};

    struct RecordingDispatcher {
        service: Arc<AutomationService>,
        calls: Mutex<Vec<(String, String)>>,
    }

    struct BlockingDispatcher {
        service: Arc<AutomationService>,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl AutomationDispatcher for BlockingDispatcher {
        async fn dispatch(&self, automation_id: &str, source_id: &str) -> Result<(), String> {
            let automation = self.service.get(automation_id).unwrap();
            for target in &automation.targets {
                self.service
                    .claim_target_exclusive(automation_id, source_id, target)
                    .unwrap();
            }
            self.started.notify_one();
            self.release.notified().await;
            Ok(())
        }
    }

    #[async_trait]
    impl AutomationDispatcher for RecordingDispatcher {
        async fn dispatch(&self, automation_id: &str, source_id: &str) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push((automation_id.into(), source_id.into()));
            let automation = self.service.get(automation_id).unwrap();
            for target in &automation.targets {
                let _ = self
                    .service
                    .claim_target_exclusive(automation_id, source_id, target)
                    .unwrap();
            }
            Ok(())
        }
    }

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2030, 1, 1, hour, 0, 0).unwrap()
    }

    fn automation(trigger: AutomationTrigger) -> Automation {
        Automation {
            id: "scheduled-review".into(),
            version: 1,
            name: "Scheduled review".into(),
            instructions: "Review the project".into(),
            owner_environment_id: "local".into(),
            harness: HarnessId::Mock,
            model: None,
            targets: vec![AutomationTarget {
                environment_id: "local".into(),
                space_id: "space-1".into(),
            }],
            trigger,
            enabled: true,
            mode: AutomationMode::ReadOnly,
            schedule_start_at: None,
        }
    }

    fn service() -> (tempfile::TempDir, Arc<AutomationService>) {
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(AutomationService::open(dir.path()).unwrap());
        (dir, service)
    }

    #[tokio::test]
    async fn scheduler_shutdown_finishes_the_in_progress_dispatch_tick() {
        let (_dir, service) = service();
        service
            .upsert(automation(AutomationTrigger::Manual))
            .unwrap();
        let crate::RunRequestOutcome::Recorded(run) = service
            .request_run("scheduled-review", "manual:shutdown-drain")
            .unwrap()
        else {
            unreachable!()
        };
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let dispatcher = BlockingDispatcher {
            service: service.clone(),
            started: started.clone(),
            release: release.clone(),
        };
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut task = tokio::spawn(run_scheduler(service.clone(), dispatcher, at(10), stop_rx));

        tokio::time::timeout(std::time::Duration::from_secs(1), started.notified())
            .await
            .expect("scheduler reaches the in-progress dispatch");
        assert_eq!(
            service.run(&run.id).unwrap().targets[0].status,
            AutomationTargetRunStatus::Running
        );
        stop_tx.send_replace(true);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut task)
                .await
                .is_err()
        );

        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cooperative shutdown joins after the dispatch tick")
            .unwrap();
        assert_eq!(
            service.run(&run.id).unwrap().targets[0].status,
            AutomationTargetRunStatus::Running,
            "shutdown must not cancel or orphan the dispatch after the durable claim"
        );
    }

    #[tokio::test]
    async fn due_once_dispatches_once_with_stable_occurrence_id() {
        let (_dir, service) = service();
        let due = at(11);
        service
            .upsert(automation(AutomationTrigger::Once { at: due }))
            .unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        scheduler_tick(&service, at(10), at(10), &dispatcher).await;
        scheduler_tick(&service, at(11), at(10), &dispatcher).await;
        scheduler_tick(&service, at(11), at(10), &dispatcher).await;

        let calls = dispatcher.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "scheduled-review");
        assert_eq!(calls[0].1, format!("schedule:{}", due.to_rfc3339()));
        let runs: Vec<AutomationRun> = service.runs(Some("scheduled-review"), None);
        assert_eq!(runs.len(), 1);
    }

    #[tokio::test]
    async fn one_time_occurrence_at_engine_start_is_due_not_missed() {
        let (_dir, service) = service();
        let starts_at = at(10);
        service
            .upsert(automation(AutomationTrigger::Once { at: starts_at }))
            .unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        scheduler_tick(&service, starts_at, starts_at, &dispatcher).await;

        let calls = dispatcher.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, schedule_source_id(starts_at));
        assert_eq!(
            service.runs(Some("scheduled-review"), None)[0].status,
            komet_proto::automation::AutomationRunStatus::Running
        );
    }

    #[tokio::test]
    async fn recurring_occurrence_at_engine_start_is_due() {
        let (_dir, service) = service();
        service
            .upsert(automation(AutomationTrigger::Recurring {
                cadence: RecurrenceCadence::EveryHours(1),
                timezone: "UTC".into(),
            }))
            .unwrap();
        let anchor = service
            .get("scheduled-review")
            .unwrap()
            .schedule_start_at
            .unwrap();
        let starts_at = anchor + chrono::Duration::hours(1);
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        scheduler_tick(&service, starts_at, starts_at, &dispatcher).await;

        let calls = dispatcher.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, schedule_source_id(starts_at));
    }

    #[tokio::test]
    async fn pending_manual_target_retries_after_an_overlapping_run_finishes() {
        let (_dir, service) = service();
        service
            .upsert(automation(AutomationTrigger::Manual))
            .unwrap();
        let active = service
            .request_run("scheduled-review", "manual:active")
            .unwrap();
        let crate::RunRequestOutcome::Recorded(active) = active else {
            unreachable!()
        };
        service
            .claim_target_exclusive(
                "scheduled-review",
                "manual:active",
                &automation(AutomationTrigger::Manual).targets[0],
            )
            .unwrap();
        let pending = service
            .request_run("scheduled-review", "manual:queued")
            .unwrap();
        let crate::RunRequestOutcome::Recorded(pending) = pending else {
            unreachable!()
        };
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        scheduler_tick(&service, at(10), at(10), &dispatcher).await;
        assert_eq!(
            service.run(&pending.id).unwrap().targets[0].status,
            AutomationTargetRunStatus::Scheduled,
            "a conflicting pending target remains durable until the active run ends"
        );

        service
            .settle_target(
                &active.id,
                &active.targets[0].target,
                AutomationTargetRunStatus::Succeeded,
                None,
                None,
            )
            .unwrap();
        scheduler_tick(&service, at(11), at(10), &dispatcher).await;
        assert_eq!(
            service.run(&pending.id).unwrap().targets[0].status,
            AutomationTargetRunStatus::Running
        );
    }

    #[tokio::test]
    async fn once_past_due_at_engine_start_is_persisted_as_missed() {
        let (_dir, service) = service();
        let due = at(9);
        service
            .upsert(automation(AutomationTrigger::Once { at: due }))
            .unwrap();
        service
            .request_run(
                "scheduled-review",
                &format!("schedule:{}", due.to_rfc3339()),
            )
            .unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        scheduler_tick(&service, at(10), at(10), &dispatcher).await;

        assert!(dispatcher.calls.lock().unwrap().is_empty());
        let runs = service.runs(Some("scheduled-review"), None);
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].status,
            komet_proto::automation::AutomationRunStatus::Missed
        );
        assert_eq!(
            runs[0].targets[0].status,
            komet_proto::automation::AutomationTargetRunStatus::Missed
        );
    }

    #[tokio::test]
    async fn recurring_schedule_created_after_engine_start_does_not_replay_past_occurrence() {
        let (_dir, service) = service();
        let created_at = Utc::now();
        let due = (created_at - chrono::Duration::hours(2))
            .with_second(0)
            .unwrap()
            .with_nanosecond(0)
            .unwrap();
        service
            .upsert(automation(AutomationTrigger::Recurring {
                cadence: RecurrenceCadence::Daily {
                    hour: due.hour() as u8,
                    minute: due.minute() as u8,
                },
                timezone: "UTC".into(),
            }))
            .unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        scheduler_tick(
            &service,
            created_at + chrono::Duration::minutes(1),
            due - chrono::Duration::hours(1),
            &dispatcher,
        )
        .await;

        assert!(
            dispatcher.calls.lock().unwrap().is_empty(),
            "a recurring schedule created after engine startup must anchor to creation, not startup"
        );
    }

    #[tokio::test]
    async fn recurring_pending_occurrence_from_before_restart_is_skipped() {
        let (_dir, service) = service();
        service
            .upsert(automation(AutomationTrigger::Recurring {
                cadence: RecurrenceCadence::EveryHours(1),
                timezone: "UTC".into(),
            }))
            .unwrap();
        let source_id = format!("schedule:{}", at(9).to_rfc3339());
        service.request_run("scheduled-review", &source_id).unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        scheduler_tick(&service, at(10), at(10), &dispatcher).await;

        assert!(dispatcher.calls.lock().unwrap().is_empty());
        let run = service
            .runs(Some("scheduled-review"), None)
            .into_iter()
            .find(|run| run.source_id == source_id)
            .unwrap();
        assert_eq!(
            run.status,
            komet_proto::automation::AutomationRunStatus::Missed
        );
        assert_eq!(run.targets[0].status, AutomationTargetRunStatus::Missed);
    }

    #[tokio::test]
    async fn hourly_schedule_keeps_its_anchor_after_restart_and_long_runs() {
        let (_dir, service) = service();
        service
            .upsert(automation(AutomationTrigger::Recurring {
                cadence: RecurrenceCadence::EveryHours(1),
                timezone: "UTC".into(),
            }))
            .unwrap();
        let anchor = service
            .get("scheduled-review")
            .unwrap()
            .schedule_start_at
            .unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        // Restart 45 minutes after the phase anchor; the next occurrence is
        // still at +1h rather than one hour after engine startup.
        scheduler_tick(
            &service,
            anchor + chrono::Duration::minutes(65),
            anchor + chrono::Duration::minutes(45),
            &dispatcher,
        )
        .await;
        let first_occurrence = anchor + chrono::Duration::hours(1);
        assert_eq!(
            dispatcher.calls.lock().unwrap()[0].1,
            schedule_source_id(first_occurrence)
        );

        let first_run = service
            .runs(Some("scheduled-review"), None)
            .into_iter()
            .find(|run| run.source_id == schedule_source_id(first_occurrence))
            .unwrap();
        service
            .record_target(
                &first_run.id,
                &first_run.targets[0].target,
                AutomationTargetRunStatus::Succeeded,
                None,
                None,
            )
            .unwrap();
        let finished_at = anchor + chrono::Duration::hours(2) + chrono::Duration::minutes(30);
        service
            .set_run_status(
                &first_run.id,
                komet_proto::automation::AutomationRunStatus::Succeeded,
                Some(finished_at),
            )
            .unwrap();

        // A long-running task skips the missed +2h occurrence, but preserves
        // the original phase and dispatches at +3h, not completion +1h.
        scheduler_tick(
            &service,
            anchor + chrono::Duration::hours(3) + chrono::Duration::minutes(5),
            anchor + chrono::Duration::minutes(45),
            &dispatcher,
        )
        .await;
        let calls = dispatcher.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1].1,
            schedule_source_id(anchor + chrono::Duration::hours(3))
        );
    }

    #[tokio::test]
    async fn recurring_schedule_skips_occurrences_missed_while_engine_was_stopped() {
        let (_dir, service) = service();
        service
            .upsert(automation(AutomationTrigger::Recurring {
                cadence: RecurrenceCadence::EveryHours(1),
                timezone: "UTC".into(),
            }))
            .unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };

        // The schedule's anchor is the new engine start, not a burst of
        // occurrences accumulated while it was offline.
        scheduler_tick(&service, at(10), at(10), &dispatcher).await;
        assert!(dispatcher.calls.lock().unwrap().is_empty());
        scheduler_tick(&service, at(11), at(10), &dispatcher).await;
        scheduler_tick(&service, at(13), at(10), &dispatcher).await;

        assert_eq!(dispatcher.calls.lock().unwrap().len(), 1);
        let runs = service.runs(Some("scheduled-review"), None);
        assert_eq!(runs.len(), 1, "active work must not accumulate a backlog");
        service
            .record_target(
                &runs[0].id,
                &runs[0].targets[0].target,
                komet_proto::automation::AutomationTargetRunStatus::Succeeded,
                None,
                None,
            )
            .unwrap();
        service
            .set_run_status(
                &runs[0].id,
                komet_proto::automation::AutomationRunStatus::Succeeded,
                Some(at(13)),
            )
            .unwrap();
        scheduler_tick(&service, at(13), at(10), &dispatcher).await;
        assert_eq!(dispatcher.calls.lock().unwrap().len(), 1);
    }
}
