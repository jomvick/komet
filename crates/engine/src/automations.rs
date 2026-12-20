//! Durable schedule dispatch for engine-owned automations.

use std::collections::{HashMap, HashSet};
use std::sync::Weak;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use komet_proto::{
    WatchWorkspaceFilesRequest, WorkspaceTarget,
    automation::{
        Automation, AutomationEventKind, AutomationRun, AutomationRunStatus,
        AutomationTargetRunStatus, AutomationTrigger,
    },
};
use komet_rpc::{RpcClient, memory_client, methods};

use crate::{AutomationService, EngineCore, WorkspaceFiles};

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
    if let Err(error) = service.flush_event_batches(now) {
        tracing::warn!(%error, "could not flush durable automation event batches");
    }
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
        let workspace_files = initial_core.workspace_files.clone();
        drop(initial_core);
        let dispatcher = CoreAutomationDispatcher { core };
        run_scheduler_with_files(
            service,
            dispatcher,
            Utc::now(),
            stop_rx,
            Some(workspace_files),
        )
        .await;
    });
    SchedulerHandle {
        stop_tx,
        task: Some(task),
    }
}

#[cfg(test)]
async fn run_scheduler<D: AutomationDispatcher + 'static>(
    service: std::sync::Arc<AutomationService>,
    dispatcher: D,
    started_at: DateTime<Utc>,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    run_scheduler_with_files(service, dispatcher, started_at, stop_rx, None).await;
}

async fn run_scheduler_with_files<D: AutomationDispatcher + 'static>(
    service: std::sync::Arc<AutomationService>,
    dispatcher: D,
    started_at: DateTime<Utc>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    workspace_files: Option<WorkspaceFiles>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let mut file_watchers: HashMap<
        String,
        (
            tokio_util::sync::CancellationToken,
            tokio::task::JoinHandle<()>,
        ),
    > = HashMap::new();
    loop {
        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow_and_update() {
                    break;
                }
            }
            _ = interval.tick() => {
                if let Some(files) = &workspace_files {
                    reconcile_file_watchers(&service, files, &mut file_watchers).await;
                }
                scheduler_tick(&service, Utc::now(), started_at, &dispatcher).await;
            }
        }
    }
    for (_, (cancel, task)) in file_watchers.drain() {
        cancel.cancel();
        let _ = task.await;
    }
}

async fn reconcile_file_watchers(
    service: &std::sync::Arc<AutomationService>,
    workspace_files: &WorkspaceFiles,
    watchers: &mut HashMap<
        String,
        (
            tokio_util::sync::CancellationToken,
            tokio::task::JoinHandle<()>,
        ),
    >,
) {
    let desired = service
        .automations()
        .into_iter()
        .filter(|automation| automation.enabled)
        .filter(|automation| {
            matches!(
                &automation.trigger,
                AutomationTrigger::Event {
                    kind: AutomationEventKind::ProjectFilesChanged,
                    ..
                }
            )
        })
        .flat_map(|automation| automation.targets)
        .filter(|target| target.environment_id == crate::environments::LOCAL_ENV_ID)
        .map(|target| target.space_id)
        .collect::<HashSet<_>>();

    let obsolete = watchers
        .keys()
        .filter(|space_id| !desired.contains(*space_id))
        .cloned()
        .collect::<Vec<_>>();
    for space_id in obsolete {
        if let Some((cancel, task)) = watchers.remove(&space_id) {
            cancel.cancel();
            let _ = task.await;
        }
    }

    for space_id in desired {
        if watchers.contains_key(&space_id) {
            continue;
        }
        let request = WatchWorkspaceFilesRequest {
            target: WorkspaceTarget {
                chat_id: None,
                space_id: Some(space_id.clone()),
                checkout_path: None,
            },
        };
        let mut subscription = match workspace_files.watch_files(request).await {
            Ok(subscription) => subscription,
            Err(error) => {
                tracing::debug!(space = %space_id, %error, "automation file watcher unavailable; retrying");
                continue;
            }
        };
        let target = komet_proto::automation::AutomationTarget {
            environment_id: crate::environments::LOCAL_ENV_ID.to_string(),
            space_id: space_id.clone(),
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let task_cancel = cancel.clone();
        let service = service.clone();
        let task = tokio::spawn(async move {
            let watcher_id = crate::new_id();
            loop {
                let changes = tokio::select! {
                    _ = task_cancel.cancelled() => return,
                    changes = subscription.recv() => changes,
                };
                let Some(changes) = changes else { return };
                if changes.coverage_gap {
                    let event_id = format!("file-gap:{watcher_id}:{}", changes.sequence);
                    if let Err(error) = service.mark_event_gap(
                        &event_id,
                        AutomationEventKind::ProjectFilesChanged,
                        &target,
                        Utc::now(),
                    ) {
                        tracing::warn!(space = %target.space_id, %error, "could not persist automation watcher gap");
                    }
                }
                if !changes.changes.is_empty() {
                    let event_id = format!("file:{watcher_id}:{}", changes.sequence);
                    if let Err(error) = service.ingest_event(
                        &event_id,
                        AutomationEventKind::ProjectFilesChanged,
                        &target,
                        None,
                        Utc::now(),
                    ) {
                        tracing::warn!(space = %target.space_id, %error, "could not persist automation file event");
                    }
                }
            }
        });
        watchers.insert(space_id, (cancel, task));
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
    use super::{
        AutomationDispatcher, run_scheduler, run_scheduler_with_files, schedule_source_id,
        scheduler_tick,
    };
    use crate::AutomationService;
    use async_trait::async_trait;
    use chrono::{DateTime, TimeZone, Timelike, Utc};
    use komet_proto::{
        HarnessId,
        automation::{
            Automation, AutomationEventKind, AutomationMode, AutomationRun, AutomationTarget,
            AutomationTargetRunStatus, AutomationTrigger, RecurrenceCadence,
        },
    };
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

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
            let run = self
                .service
                .runs(Some(automation_id), None)
                .into_iter()
                .find(|run| run.source_id == source_id)
                .ok_or_else(|| "run record missing".to_string())?;
            for row in &run.targets {
                let _ = self
                    .service
                    .claim_target_exclusive(automation_id, source_id, &row.target)
                    .map_err(|error| error.to_string())?;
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
            allowed_composio_tools: vec![],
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
    async fn owned_file_watcher_turns_a_concrete_change_into_a_scoped_event_run() {
        let dirs = tempfile::tempdir().unwrap();
        let engine_dir = dirs.path().join("engine");
        let core = crate::EngineCore::assemble(
            &engine_dir,
            std::sync::Arc::new(crate::HarnessRegistry::new()),
            HarnessId::Mock,
            None,
        )
        .unwrap();
        let project = dirs.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        core.workspace
            .create_space(
                "space-1",
                &core.device_id,
                project.to_str().unwrap(),
                Some("Watched project".into()),
                false,
            )
            .unwrap();
        let service = core.automations.clone();
        service
            .upsert(automation(AutomationTrigger::Event {
                kind: AutomationEventKind::ProjectFilesChanged,
                debounce_seconds: 0,
                space_ids: Vec::new(),
            }))
            .unwrap();
        let dispatcher = RecordingDispatcher {
            service: service.clone(),
            calls: Mutex::new(Vec::new()),
        };
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_scheduler_with_files(
            service.clone(),
            dispatcher,
            Utc::now(),
            stop_rx,
            Some(core.workspace_files.clone()),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
        std::fs::write(project.join("changed.txt"), "hello").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if service
                    .runs(Some("scheduled-review"), None)
                    .iter()
                    .any(|run| run.source_id.starts_with("event-batch:"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("file watcher should persist a target-scoped event run");
        let run = service.runs(Some("scheduled-review"), None).remove(0);
        assert!(run.source_id.starts_with("event-batch:"));
        assert_eq!(run.targets.len(), 1);
        assert_eq!(run.targets[0].target.space_id, "space-1");
        stop_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("scheduler cancels and joins its file watcher")
            .unwrap();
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
