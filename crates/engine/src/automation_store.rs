//! Durable, engine-owned automation store (`{data_dir}/automations.json`).
//!
//! Automations are local to the engine that stores them: the file sits in the
//! device data dir (never inside the profile store root), so it never enters
//! workspace/session sync. Definitions hold no tokens or credentials — an
//! automation runs on the owning engine and reuses that engine's normal
//! permission behavior untouched.
//!
//! Storage follows the [`crate::environments::EnvironmentStore`]
//! convention: a private, versioned JSON file written atomically (temp file +
//! rename, 0600). Runs live in the same file so interrupted dispatch recovers
//! consistently: on load, any run (or target row) `Running`/`Waiting` left
//! behind by a crash becomes `Interrupted`; `Scheduled` records stay durable
//! as an explicit request the scheduler (Task 4) can pick up or drop.
//!
//! Idempotency ruling (SDD ledger 2→3 / 3→4): claims are keyed by
//! `(automation_id, source_id, target_space_id)` and are durable in the store
//! — a repeated request or scheduler claim landing after a restart must find
//! the existing run instead of dispatching twice. Per-target outcomes are
//! independently writable (SDD ruling 3→5); there is no all-or-nothing fan-out.

use std::path::{Path, PathBuf};

use komet_proto::automation::{
    Automation, AutomationEventKind, AutomationRun, AutomationRunStatus, AutomationTarget,
    AutomationTargetRun, AutomationTargetRunStatus, AutomationTrigger, AutomationValidationError,
};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "automations.json";
const FILE_VERSION: u32 = 1;
/// Silently unbounded growth of definitions would let a loop or a compromised
/// client fill the data dir; a clear limit keeps failures honest.
const AUTOMATION_LIMIT: usize = 500;

#[derive(Debug)]
pub enum AutomationStoreError {
    NotFound,
    /// Re-read the stored version and retry the edit from it.
    VersionConflict {
        stored: u64,
    },
    Validation(AutomationValidationError),
    /// The threshold is a store policy limit, not a validation of one value.
    TooManyDefinitions,
    /// The file could not be written; the copy on disk is unchanged.
    Io(std::io::Error),
}

impl std::fmt::Display for AutomationStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no such automation, run or run target"),
            Self::VersionConflict { stored } => {
                write!(f, "stale automation version (stored: {stored})")
            }
            Self::Validation(err) => write!(f, "automation validation: {err}"),
            Self::TooManyDefinitions => {
                write!(
                    f,
                    "automation definition limit ({AUTOMATION_LIMIT}) reached"
                )
            }
            Self::Io(err) => write!(f, "automations file: {err}"),
        }
    }
}

impl PartialEq for AutomationStoreError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::NotFound, Self::NotFound)
            | (Self::TooManyDefinitions, Self::TooManyDefinitions) => true,
            (Self::VersionConflict { stored: a }, Self::VersionConflict { stored: b }) => a == b,
            (Self::Validation(a), Self::Validation(b)) => a == b,
            (Self::Io(a), Self::Io(b)) => a.to_string() == b.to_string(),
            _ => false,
        }
    }
}

impl Eq for AutomationStoreError {}

impl std::error::Error for AutomationStoreError {}

impl From<std::io::Error> for AutomationStoreError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileBody {
    v: u32,
    #[serde(default)]
    automations: Vec<Automation>,
    #[serde(default)]
    runs: Vec<AutomationRun>,
    #[serde(default)]
    pending_events: Vec<PendingEventBatch>,
    #[serde(default)]
    seen_event_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AutomationStore {
    path: PathBuf,
    automations: Vec<Automation>,
    runs: Vec<AutomationRun>,
    pending_events: Vec<PendingEventBatch>,
    seen_event_ids: Vec<String>,
}

/// A run-now / occurrence request recorded in the store. Idempotency contract:
/// a request the store has already recorded returns that run again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", content = "run", rename_all = "camelCase")]
pub enum RunRequestOutcome {
    /// New durable run (`Scheduled`). Dispatch is the scheduler's job (Task 4);
    /// the request itself is already durable on disk.
    Recorded(AutomationRun),
    /// This `(automation, source)` pair was already recorded; same run returned.
    Existing(AutomationRun),
}

/// A claimed `(automation, source_id, target)` triple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetClaim {
    /// The target row moved `Scheduled → Running`; dispatch may proceed.
    Claimed,
    /// A sibling run already owns this target; the new run remains scheduled.
    WaitingForActiveRun { run_id: String },
    /// Some other dispatch — possibly from a process that is gone — already
    /// claimed this target; it must not run again.
    AlreadyClaimed {
        run_id: String,
        status: AutomationTargetRunStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingEventBatch {
    automation_id: String,
    target: AutomationTarget,
    kind: AutomationEventKind,
    source_id: String,
    first_seen: chrono::DateTime<chrono::Utc>,
    last_seen: chrono::DateTime<chrono::Utc>,
    due_at: chrono::DateTime<chrono::Utc>,
}

const SEEN_EVENT_LIMIT: usize = 8192;

impl AutomationStore {
    /// An empty store for a data dir whose file could not be read. Callers must
    /// keep it read-only (as [`crate::environments::EnvironmentStore`]).
    pub fn empty(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(FILE_NAME),
            automations: Vec::new(),
            runs: Vec::new(),
            pending_events: Vec::new(),
            seen_event_ids: Vec::new(),
        }
    }

    /// Load the store with interrupted-run recovery: anything a crashed
    /// process left mid-flight (`Running`/`Waiting`) becomes `Interrupted`;
    /// `Scheduled` records stay durable.
    pub fn load(data_dir: &Path) -> Result<Self, std::io::Error> {
        let path = data_dir.join(FILE_NAME);
        let body = match std::fs::read(&path) {
            Ok(bytes) => {
                let body: FileBody = serde_json::from_slice(&bytes)
                    .map_err(|err| std::io::Error::other(format!("{}: {err}", path.display())))?;
                if body.v != FILE_VERSION {
                    return Err(std::io::Error::other(format!(
                        "{}: unsupported automations file version {}",
                        path.display(),
                        body.v
                    )));
                }
                body
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => FileBody::default(),
            Err(err) => return Err(err),
        };
        let recovered_at = chrono::Utc::now();
        let mut runs = body.runs;
        for run in &mut runs {
            recover_interrupted(run, recovered_at);
        }
        Ok(Self {
            path,
            automations: body.automations,
            runs,
            pending_events: body.pending_events,
            seen_event_ids: body.seen_event_ids,
        })
    }

    /// Atomic write: private temp file + rename. A half-written file can never
    /// be renamed into place.
    pub fn save(&self) -> Result<(), std::io::Error> {
        let body = FileBody {
            v: FILE_VERSION,
            automations: self.automations.clone(),
            runs: self.runs.clone(),
            pending_events: self.pending_events.clone(),
            seen_event_ids: self.seen_event_ids.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&body).map_err(std::io::Error::other)?;
        let tmp = self.path.with_extension("json.tmp");
        write_private(&tmp, &bytes)?;
        std::fs::rename(&tmp, &self.path)
    }

    pub fn automations(&self) -> &[Automation] {
        &self.automations
    }

    pub fn get(&self, id: &str) -> Option<Automation> {
        self.automations
            .iter()
            .find(|automation| automation.id == id)
            .cloned()
    }

    /// Newest-first run records for one automation (`None` = all), bounded run
    /// history per `limit`.
    pub fn runs(&self, automation_id: Option<&str>, limit: Option<usize>) -> Vec<AutomationRun> {
        let mut runs = self
            .runs
            .iter()
            .filter(|run| automation_id.is_none_or(|id| run.automation_id == id))
            .cloned()
            .collect::<Vec<_>>();
        runs.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        runs.truncate(limit.unwrap_or(runs.len()));
        runs
    }

    pub fn run(&self, run_id: &str) -> Option<AutomationRun> {
        self.runs.iter().find(|run| run.id == run_id).cloned()
    }

    /// Create (version must be a fresh `1`) or update (version must equal the
    /// stored one — optimistic concurrency; the stored definition is bumped).
    /// Invalid definitions are never applied: the store is unchanged on error.
    pub fn upsert(&mut self, automation: Automation) -> Result<Automation, AutomationStoreError> {
        automation
            .validate()
            .map_err(AutomationStoreError::Validation)?;
        if let Some(existing) = self
            .automations
            .iter()
            .find(|a| a.id == automation.id)
            .cloned()
        {
            if automation.version != existing.version {
                return Err(AutomationStoreError::VersionConflict {
                    stored: existing.version,
                });
            }
            let definition_changed = automation.name != existing.name
                || automation.instructions != existing.instructions
                || automation.owner_environment_id != existing.owner_environment_id
                || automation.harness != existing.harness
                || automation.model != existing.model
                || automation.targets != existing.targets
                || automation.trigger != existing.trigger
                || automation.enabled != existing.enabled
                || automation.allowed_composio_tools != existing.allowed_composio_tools
                || automation.mode != existing.mode;
            let now = chrono::Utc::now();
            let updated = Automation {
                version: existing.version + 1,
                schedule_start_at: if definition_changed {
                    Some(now)
                } else {
                    existing.schedule_start_at
                },
                ..automation
            };
            let idx = self
                .automations
                .iter()
                .position(|a| a.id == updated.id)
                .expect("existing automation");
            self.automations[idx] = updated.clone();
            if definition_changed {
                self.pending_events
                    .retain(|batch| batch.automation_id != updated.id);
                for run in self
                    .runs
                    .iter_mut()
                    .filter(|run| run.automation_id == updated.id)
                {
                    cancel_scheduled_targets(
                        run,
                        "cancelled: automation definition changed before dispatch",
                        now,
                    );
                }
            }
            Ok(updated)
        } else {
            if automation.version != 1 {
                return Err(AutomationStoreError::VersionConflict { stored: 0 });
            }
            if self.automations.len() >= AUTOMATION_LIMIT {
                return Err(AutomationStoreError::TooManyDefinitions);
            }
            let mut automation = automation;
            automation.schedule_start_at = Some(chrono::Utc::now());
            self.automations.push(automation.clone());
            Ok(automation)
        }
    }

    /// Pause (`enabled: false`) / resume (`true`) — persisted, version-bumped.
    pub fn set_enabled(
        &mut self,
        id: &str,
        enabled: bool,
    ) -> Result<Automation, AutomationStoreError> {
        let existing = self
            .automations
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or(AutomationStoreError::NotFound)?;
        let was_enabled = existing.enabled;
        existing.enabled = enabled;
        if enabled
            && !was_enabled
            && matches!(
                existing.trigger,
                komet_proto::automation::AutomationTrigger::Recurring { .. }
            )
        {
            existing.schedule_start_at = Some(chrono::Utc::now());
        }
        existing.version += 1;
        let updated = existing.clone();
        if !enabled {
            self.pending_events
                .retain(|batch| batch.automation_id != id);
            let now = chrono::Utc::now();
            for run in self.runs.iter_mut().filter(|run| run.automation_id == id) {
                cancel_scheduled_targets(run, "cancelled: automation paused before dispatch", now);
            }
        }
        Ok(updated)
    }

    /// Delete a definition and its whole run history: dangling records would
    /// otherwise keep a deleted automation alive in history forever.
    pub fn remove(&mut self, id: &str) -> Result<(), AutomationStoreError> {
        let had = self.automations.iter().any(|a| a.id == id);
        if !had {
            return Err(AutomationStoreError::NotFound);
        }
        self.automations.retain(|a| a.id != id);
        self.runs.retain(|run| run.automation_id != id);
        self.pending_events
            .retain(|batch| batch.automation_id != id);
        Ok(())
    }

    /// Record a run-now (or scheduler occurrence) request durably, with every
    /// configured target pre-recorded as `Scheduled` (per-target outcomes from
    /// the first stored run representation, per the 3→5 ruling).
    pub fn request_run(
        &mut self,
        automation_id: &str,
        source_id: &str,
    ) -> Result<RunRequestOutcome, AutomationStoreError> {
        if source_id.trim().is_empty() {
            return Err(AutomationStoreError::Validation(
                AutomationValidationError::InvalidEventFilter,
            ));
        }
        let automation = self
            .get(automation_id)
            .ok_or(AutomationStoreError::NotFound)?;
        if !automation.enabled {
            return Err(AutomationStoreError::Validation(
                AutomationValidationError::InvalidEventFilter,
            ));
        }
        if let Some(existing) = self
            .runs
            .iter()
            .find(|run| run.automation_id == automation_id && run.source_id == source_id)
            .cloned()
        {
            return Ok(RunRequestOutcome::Existing(existing));
        }
        let run = new_run(&automation, source_id);
        self.runs.push(run.clone());
        Ok(RunRequestOutcome::Recorded(run))
    }

    /// Persist a one-time occurrence that was already past when this engine
    /// started. The source key is the same stable schedule key used by normal
    /// dispatch, so a later scheduler tick cannot turn it into a run.
    pub fn mark_missed(
        &mut self,
        automation_id: &str,
        source_id: &str,
    ) -> Result<RunRequestOutcome, AutomationStoreError> {
        let automation = self
            .get(automation_id)
            .ok_or(AutomationStoreError::NotFound)?;
        if let Some(index) = self
            .runs
            .iter()
            .position(|run| run.automation_id == automation_id && run.source_id == source_id)
        {
            let existing = &mut self.runs[index];
            if existing
                .targets
                .iter()
                .any(|target| target.status == AutomationTargetRunStatus::Scheduled)
            {
                mark_run_missed(existing);
            }
            return Ok(RunRequestOutcome::Existing(existing.clone()));
        }
        let mut run = new_run(&automation, source_id);
        mark_run_missed(&mut run);
        self.runs.push(run.clone());
        Ok(RunRequestOutcome::Recorded(run))
    }

    /// Record one local event and update matching per-automation/project debounce batches.
    /// Raw event IDs are persisted before matching, so replay after a later definition
    /// change cannot retroactively trigger an automation that did not exist at event time.
    pub fn ingest_event(
        &mut self,
        event_id: &str,
        kind: AutomationEventKind,
        target: &AutomationTarget,
        origin_automation_id: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), AutomationStoreError> {
        if event_id.trim().is_empty()
            || target.environment_id.trim().is_empty()
            || target.space_id.trim().is_empty()
        {
            return Err(AutomationStoreError::Validation(
                AutomationValidationError::InvalidEventFilter,
            ));
        }
        if self.seen_event_ids.iter().any(|seen| seen == event_id) {
            return Ok(());
        }
        self.seen_event_ids.push(event_id.to_string());
        if self.seen_event_ids.len() > SEEN_EVENT_LIMIT {
            self.seen_event_ids
                .drain(..self.seen_event_ids.len() - SEEN_EVENT_LIMIT);
        }

        let matches = self
            .automations
            .iter()
            .filter_map(|automation| {
                if !automation.enabled || Some(automation.id.as_str()) == origin_automation_id {
                    return None;
                }
                let AutomationTrigger::Event {
                    kind: trigger_kind,
                    debounce_seconds,
                    space_ids,
                } = &automation.trigger
                else {
                    return None;
                };
                if *trigger_kind != kind
                    || automation.owner_environment_id != target.environment_id
                    || !automation.targets.contains(target)
                    || (!space_ids.is_empty() && !space_ids.contains(&target.space_id))
                {
                    return None;
                }
                Some((automation.id.clone(), *debounce_seconds))
            })
            .collect::<Vec<_>>();

        for (automation_id, debounce_seconds) in matches {
            let due_at = now + chrono::Duration::seconds(i64::from(debounce_seconds));
            if let Some(batch) = self.pending_events.iter_mut().find(|batch| {
                batch.automation_id == automation_id
                    && batch.target == *target
                    && batch.kind == kind
            }) {
                batch.last_seen = now;
                batch.due_at = due_at;
            } else {
                self.pending_events.push(PendingEventBatch {
                    automation_id,
                    target: target.clone(),
                    kind,
                    source_id: format!("event-batch:{}", crate::new_id()),
                    first_seen: now,
                    last_seen: now,
                    due_at,
                });
            }
        }
        Ok(())
    }

    /// Record a known filesystem-monitor coverage gap as an explicit missed
    /// target-scoped run; never invent a file-change event for uncertain data.
    pub fn mark_event_gap(
        &mut self,
        event_id: &str,
        kind: AutomationEventKind,
        target: &AutomationTarget,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), AutomationStoreError> {
        if event_id.trim().is_empty() {
            return Err(AutomationStoreError::Validation(
                AutomationValidationError::InvalidEventFilter,
            ));
        }
        if self.seen_event_ids.iter().any(|seen| seen == event_id) {
            return Ok(());
        }
        self.seen_event_ids.push(event_id.to_string());
        if self.seen_event_ids.len() > SEEN_EVENT_LIMIT {
            self.seen_event_ids
                .drain(..self.seen_event_ids.len() - SEEN_EVENT_LIMIT);
        }
        for automation in self.automations.iter().filter(|automation| {
            automation.enabled
                && automation.owner_environment_id == target.environment_id
                && automation.targets.contains(target)
                && matches!(
                    &automation.trigger,
                    AutomationTrigger::Event { kind: trigger_kind, space_ids, .. }
                        if *trigger_kind == kind
                            && (space_ids.is_empty() || space_ids.contains(&target.space_id))
                )
        }) {
            let source_id = format!("event-gap:{event_id}");
            if self
                .runs
                .iter()
                .any(|run| run.automation_id == automation.id && run.source_id == source_id)
            {
                continue;
            }
            let mut run = new_run_for_targets(automation, &source_id, std::slice::from_ref(target));
            run.targets[0].status = AutomationTargetRunStatus::Missed;
            run.targets[0].detail = Some(
                "missed: filesystem watcher lost coverage; project changes may not be observed"
                    .into(),
            );
            run.status = AutomationRunStatus::Missed;
            run.finished_at = Some(now);
            self.runs.push(run);
        }
        Ok(())
    }

    /// Atomically materialize expired debounce batches as target-scoped runs.
    /// Only the project that emitted the event is included in each run.
    pub fn flush_event_batches(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<AutomationRun>, AutomationStoreError> {
        let due = self
            .pending_events
            .iter()
            .filter(|batch| batch.due_at <= now)
            .cloned()
            .collect::<Vec<_>>();
        let mut created = Vec::new();
        for batch in due {
            let Some(automation) = self.get(&batch.automation_id) else {
                self.pending_events
                    .retain(|pending| pending.source_id != batch.source_id);
                continue;
            };
            let valid = automation.enabled
                && automation.owner_environment_id == batch.target.environment_id
                && automation.targets.contains(&batch.target)
                && matches!(automation.trigger, AutomationTrigger::Event { kind, .. } if kind == batch.kind);
            if !valid {
                self.pending_events
                    .retain(|pending| pending.source_id != batch.source_id);
                continue;
            }
            let existing = self.runs.iter().find(|run| {
                run.automation_id == batch.automation_id && run.source_id == batch.source_id
            });
            if existing.is_none() {
                let run = new_run_for_targets(
                    &automation,
                    &batch.source_id,
                    std::slice::from_ref(&batch.target),
                );
                self.runs.push(run.clone());
                created.push(run);
            }
            self.pending_events
                .retain(|pending| pending.source_id != batch.source_id);
        }
        Ok(created)
    }

    /// Atomically claim one `(automation_id, source_id, target)` triple: the
    /// claim ledger is the run record itself, so claims survive restarts. A
    /// stand-alone claim (no recorded run yet) creates the run first — its
    /// target rows all `Scheduled` except the claimed one (`Running`).
    pub fn claim_target(
        &mut self,
        automation_id: &str,
        source_id: &str,
        target: &AutomationTarget,
    ) -> Result<TargetClaim, AutomationStoreError> {
        self.claim_target_inner(automation_id, source_id, target, false)
    }

    /// Claim with the active-run check in the same store transaction. The
    /// mutex-backed service serializes this check with the durable transition,
    /// so simultaneous occurrences cannot both enter the same project.
    pub fn claim_target_exclusive(
        &mut self,
        automation_id: &str,
        source_id: &str,
        target: &AutomationTarget,
    ) -> Result<TargetClaim, AutomationStoreError> {
        self.claim_target_inner(automation_id, source_id, target, true)
    }

    fn claim_target_inner(
        &mut self,
        automation_id: &str,
        source_id: &str,
        target: &AutomationTarget,
        exclusive: bool,
    ) -> Result<TargetClaim, AutomationStoreError> {
        let automation = self
            .get(automation_id)
            .ok_or(AutomationStoreError::NotFound)?;
        let run_id = if let Some(existing) = self
            .runs
            .iter()
            .find(|run| run.automation_id == automation_id && run.source_id == source_id)
        {
            existing.id.clone()
        } else {
            let run = new_run(&automation, source_id);
            let id = run.id.clone();
            self.runs.push(run);
            id
        };
        let current = self
            .runs
            .iter()
            .find(|run| run.id == run_id)
            .and_then(|run| {
                run.targets
                    .iter()
                    .find(|row| row.target == *target)
                    .map(|row| row.status)
            })
            .ok_or(AutomationStoreError::NotFound)?;
        if current != AutomationTargetRunStatus::Scheduled {
            return Ok(TargetClaim::AlreadyClaimed {
                run_id,
                status: current,
            });
        }
        if exclusive
            && self.runs.iter().any(|run| {
                run.automation_id == automation_id
                    && run.source_id != source_id
                    && run.targets.iter().any(|row| {
                        row.target == *target
                            && matches!(
                                row.status,
                                AutomationTargetRunStatus::Running
                                    | AutomationTargetRunStatus::Waiting
                                    | AutomationTargetRunStatus::NeedsAttention
                            )
                    })
            })
        {
            return Ok(TargetClaim::WaitingForActiveRun { run_id });
        }
        let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id) else {
            return Err(AutomationStoreError::NotFound);
        };
        let row = run
            .targets
            .iter_mut()
            .find(|row| row.target == *target)
            .expect("row just found");
        row.status = AutomationTargetRunStatus::Running;
        run.status = AutomationRunStatus::Running;
        Ok(TargetClaim::Claimed)
    }

    /// Per-target outcome write (Task 5's journaling surface). Run-level status
    /// is a separate explicit decision — no hidden all-or-nothing aggregation.
    pub fn record_target(
        &mut self,
        run_id: &str,
        target: &AutomationTarget,
        status: AutomationTargetRunStatus,
        chat_id: Option<String>,
        detail: Option<String>,
    ) -> Result<AutomationRun, AutomationStoreError> {
        let run = self
            .runs
            .iter_mut()
            .find(|run| run.id == run_id)
            .ok_or(AutomationStoreError::NotFound)?;
        // A run's automation must still exist: remove() drops both together.
        if !self.automations.iter().any(|a| a.id == run.automation_id) {
            return Err(AutomationStoreError::NotFound);
        }
        let row = run
            .targets
            .iter_mut()
            .find(|row| row.target == *target)
            .ok_or(AutomationStoreError::NotFound)?;
        row.status = status;
        row.chat_id = chat_id;
        row.detail = detail;
        Ok(run.clone())
    }

    /// Explicit run-level status/finish write.
    pub fn set_run_status(
        &mut self,
        run_id: &str,
        status: AutomationRunStatus,
        finished_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<AutomationRun, AutomationStoreError> {
        let run = self
            .runs
            .iter_mut()
            .find(|run| run.id == run_id)
            .ok_or(AutomationStoreError::NotFound)?;
        run.status = status;
        run.finished_at = finished_at;
        Ok(run.clone())
    }

    /// Record one target's status and derive the run's status from all of its
    /// targets in the same write, so concurrent target settlements can't
    /// leave a stale run-level status behind.
    pub fn settle_target(
        &mut self,
        run_id: &str,
        target: &AutomationTarget,
        status: AutomationTargetRunStatus,
        chat_id: Option<String>,
        detail: Option<String>,
    ) -> Result<AutomationRun, AutomationStoreError> {
        self.record_target(run_id, target, status, chat_id, detail)?;
        let run = self
            .runs
            .iter_mut()
            .find(|run| run.id == run_id)
            .ok_or(AutomationStoreError::NotFound)?;
        run.status = komet_proto::automation::aggregate_run_status(&run.targets);
        run.finished_at = if run.status.is_terminal() {
            run.finished_at.or_else(|| Some(chrono::Utc::now()))
        } else {
            None
        };
        Ok(run.clone())
    }
}

fn new_run(automation: &Automation, source_id: &str) -> AutomationRun {
    new_run_for_targets(automation, source_id, &automation.targets)
}

fn new_run_for_targets(
    automation: &Automation,
    source_id: &str,
    targets: &[AutomationTarget],
) -> AutomationRun {
    AutomationRun {
        id: crate::new_id(),
        automation_id: automation.id.clone(),
        source_id: source_id.to_string(),
        started_at: chrono::Utc::now(),
        finished_at: None,
        status: AutomationRunStatus::Scheduled,
        targets: targets
            .iter()
            .map(|target| AutomationTargetRun {
                target: target.clone(),
                status: AutomationTargetRunStatus::Scheduled,
                chat_id: None,
                detail: None,
            })
            .collect(),
    }
}

fn cancel_scheduled_targets(
    run: &mut AutomationRun,
    reason: &str,
    cancelled_at: chrono::DateTime<chrono::Utc>,
) {
    for target in &mut run.targets {
        if target.status == AutomationTargetRunStatus::Scheduled {
            target.status = AutomationTargetRunStatus::Cancelled;
            target.detail = Some(reason.into());
        }
    }
    run.status = komet_proto::automation::aggregate_run_status(&run.targets);
    if run.status.is_terminal() {
        run.finished_at.get_or_insert(cancelled_at);
    } else {
        run.finished_at = None;
    }
}

fn mark_run_missed(run: &mut AutomationRun) {
    for target in &mut run.targets {
        if target.status == AutomationTargetRunStatus::Scheduled {
            target.status = AutomationTargetRunStatus::Missed;
            target.detail = Some("missed: schedule occurrence elapsed before dispatch".into());
        }
    }
    run.status = komet_proto::automation::aggregate_run_status(&run.targets);
    run.finished_at = run.status.is_terminal().then(chrono::Utc::now);
}

fn recover_interrupted(run: &mut AutomationRun, recovered_at: chrono::DateTime<chrono::Utc>) {
    let mut touched = false;
    for row in &mut run.targets {
        if matches!(
            row.status,
            AutomationTargetRunStatus::Running
                | AutomationTargetRunStatus::Waiting
                | AutomationTargetRunStatus::NeedsAttention
        ) {
            row.status = AutomationTargetRunStatus::Interrupted;
            row.detail = Some("interrupted: engine restarted mid-run".into());
            touched = true;
        }
    }
    if touched
        || matches!(
            run.status,
            AutomationRunStatus::Running
                | AutomationRunStatus::Waiting
                | AutomationRunStatus::NeedsAttention
        )
    {
        run.status = AutomationRunStatus::Interrupted;
        run.finished_at.get_or_insert(recovered_at);
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    use std::io::Write;
    {
        let mut file = std::fs::File::create(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    Ok(())
}

/// Change snapshot published on the watch channel: every run record of this
/// engine, newest first. Cloned-out under the same lock discipline as reads.
pub type RunsSnapshot = std::sync::Arc<Vec<AutomationRun>>;

/// Lock-disciplined view over one [`AutomationStore`]: every operation locks
/// the process-wide store, applies, saves (durability first — a mutation only
/// "happened" once the file has the new state), then republishes. Attached
/// only on the device's own workspace service, never on env connections.
pub struct AutomationService {
    store: std::sync::Mutex<AutomationStore>,
    runs_tx: tokio::sync::watch::Sender<RunsSnapshot>,
}

impl AutomationService {
    /// Open the store. Recovery errors surface — a silently reset store would
    /// lose every naively-trusting definition caller's visibility.
    pub fn open(data_dir: &Path) -> Result<Self, std::io::Error> {
        std::fs::create_dir_all(data_dir)?;
        let store = AutomationStore::load(data_dir)?;
        let initial = RunsSnapshot::default();
        let (runs_tx, _) = tokio::sync::watch::channel(initial);
        let service = Self {
            store: std::sync::Mutex::new(store),
            runs_tx,
        };
        service.publish();
        Ok(service)
    }

    fn with_store<T>(
        &self,
        op: impl FnOnce(&mut AutomationStore) -> Result<T, AutomationStoreError>,
    ) -> Result<T, AutomationStoreError> {
        let mut guard = self
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = guard.clone();
        let result = op(&mut next)?;
        next.save()?;
        *guard = next;
        drop(guard);
        self.publish();
        Ok(result)
    }

    fn publish(&self) {
        let guard = self
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = RunsSnapshot::new(guard.runs(None, None));
        let _ = self.runs_tx.send_replace(snapshot);
    }

    /// Subscribe to run-record snapshots (current value first).
    pub fn watch_runs(&self) -> tokio::sync::watch::Receiver<RunsSnapshot> {
        self.runs_tx.subscribe()
    }

    /// Wait for every already-started automation target to reach a terminal
    /// state. Scheduled work is intentionally left durable for the next engine.
    pub async fn wait_for_idle(&self) {
        let mut runs = self.watch_runs();
        loop {
            let active = runs.borrow_and_update().iter().any(|run| {
                run.targets.iter().any(|target| {
                    matches!(
                        target.status,
                        AutomationTargetRunStatus::Running
                            | AutomationTargetRunStatus::Waiting
                            | AutomationTargetRunStatus::NeedsAttention
                    )
                })
            });
            if !active || runs.changed().await.is_err() {
                return;
            }
        }
    }

    // -- Reads ---------------------------------------------------------------
    pub fn automations(&self) -> Vec<Automation> {
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .automations()
            .to_vec()
    }

    pub fn get(&self, id: &str) -> Option<Automation> {
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
    }

    pub fn runs(&self, automation_id: Option<&str>, limit: Option<usize>) -> Vec<AutomationRun> {
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runs(automation_id, limit)
    }

    pub fn run(&self, run_id: &str) -> Option<AutomationRun> {
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .run(run_id)
    }

    // -- Definition mutations --------------------------------------------------
    pub fn upsert(&self, automation: Automation) -> Result<Automation, AutomationStoreError> {
        self.with_store(|store| store.upsert(automation))
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<Automation, AutomationStoreError> {
        self.with_store(|store| store.set_enabled(id, enabled))
    }

    pub fn remove(&self, id: &str) -> Result<(), AutomationStoreError> {
        self.with_store(|store| store.remove(id))
    }

    // -- Run record mutations ---------------------------------------------------
    pub fn request_run(
        &self,
        automation_id: &str,
        source_id: &str,
    ) -> Result<RunRequestOutcome, AutomationStoreError> {
        self.with_store(|store| store.request_run(automation_id, source_id))
    }

    pub fn mark_missed(
        &self,
        automation_id: &str,
        source_id: &str,
    ) -> Result<RunRequestOutcome, AutomationStoreError> {
        self.with_store(|store| store.mark_missed(automation_id, source_id))
    }

    pub fn ingest_event(
        &self,
        event_id: &str,
        kind: AutomationEventKind,
        target: &AutomationTarget,
        origin_automation_id: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), AutomationStoreError> {
        self.with_store(|store| {
            store.ingest_event(event_id, kind, target, origin_automation_id, now)
        })
    }

    pub fn flush_event_batches(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<AutomationRun>, AutomationStoreError> {
        let mut guard = self
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.pending_events.iter().any(|batch| batch.due_at <= now) {
            return Ok(Vec::new());
        }
        let mut next = guard.clone();
        let pending_before = next.pending_events.len();
        let runs_before = next.runs.len();
        let created = next.flush_event_batches(now)?;
        if pending_before == next.pending_events.len() && runs_before == next.runs.len() {
            return Ok(created);
        }
        next.save()?;
        *guard = next;
        drop(guard);
        self.publish();
        Ok(created)
    }

    pub fn mark_event_gap(
        &self,
        event_id: &str,
        kind: AutomationEventKind,
        target: &AutomationTarget,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), AutomationStoreError> {
        self.with_store(|store| store.mark_event_gap(event_id, kind, target, now))
    }

    pub fn claim_target(
        &self,
        automation_id: &str,
        source_id: &str,
        target: &AutomationTarget,
    ) -> Result<TargetClaim, AutomationStoreError> {
        self.with_store(|store| store.claim_target(automation_id, source_id, target))
    }

    pub fn claim_target_exclusive(
        &self,
        automation_id: &str,
        source_id: &str,
        target: &AutomationTarget,
    ) -> Result<TargetClaim, AutomationStoreError> {
        self.with_store(|store| store.claim_target_exclusive(automation_id, source_id, target))
    }

    pub fn record_target(
        &self,
        run_id: &str,
        target: &AutomationTarget,
        status: AutomationTargetRunStatus,
        chat_id: Option<String>,
        detail: Option<String>,
    ) -> Result<AutomationRun, AutomationStoreError> {
        self.with_store(|store| store.record_target(run_id, target, status, chat_id, detail))
    }

    pub fn set_run_status(
        &self,
        run_id: &str,
        status: AutomationRunStatus,
        finished_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<AutomationRun, AutomationStoreError> {
        self.with_store(|store| store.set_run_status(run_id, status, finished_at))
    }

    pub fn settle_target(
        &self,
        run_id: &str,
        target: &AutomationTarget,
        status: AutomationTargetRunStatus,
        chat_id: Option<String>,
        detail: Option<String>,
    ) -> Result<AutomationRun, AutomationStoreError> {
        self.with_store(|store| store.settle_target(run_id, target, status, chat_id, detail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use komet_proto::{HarnessId, automation::AutomationTrigger};

    fn definition(id: &str) -> Automation {
        Automation {
            id: id.to_string(),
            version: 1,
            name: "Daily review".into(),
            instructions: "Review open tasks, keep it local.".into(),
            owner_environment_id: "local".into(),
            harness: HarnessId::Codex,
            model: None,
            allowed_composio_tools: vec![],
            targets: vec![AutomationTarget {
                environment_id: "local".into(),
                space_id: "space-1".into(),
            }],
            trigger: AutomationTrigger::Once {
                at: chrono::Utc::now() + chrono::Duration::hours(1),
            },
            enabled: true,
            mode: Default::default(),
            schedule_start_at: None,
        }
    }

    fn target() -> AutomationTarget {
        AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-1".into(),
        }
    }

    fn event_definition(id: &str) -> Automation {
        let mut automation = definition(id);
        automation.targets.push(AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-2".into(),
        });
        automation.trigger = AutomationTrigger::Event {
            kind: komet_proto::automation::AutomationEventKind::ProjectFilesChanged,
            debounce_seconds: 5,
            space_ids: Vec::new(),
        };
        automation
    }

    #[test]
    fn event_filters_and_origin_suppression_are_applied_before_debounce() {
        use chrono::{TimeZone, Utc};
        use komet_proto::automation::AutomationEventKind;

        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        let mut automation = event_definition("event-filtered");
        automation.trigger = AutomationTrigger::Event {
            kind: AutomationEventKind::ProjectFilesChanged,
            debounce_seconds: 0,
            space_ids: vec!["space-2".into()],
        };
        service.upsert(automation).unwrap();
        let at = Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap();
        let target_one = target();
        let target_two = AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-2".into(),
        };
        service
            .ingest_event(
                "filtered:space-1",
                AutomationEventKind::ProjectFilesChanged,
                &target_one,
                None,
                at,
            )
            .unwrap();
        service
            .ingest_event(
                "origin:space-2",
                AutomationEventKind::ProjectFilesChanged,
                &target_two,
                Some("event-filtered"),
                at,
            )
            .unwrap();
        assert!(service.flush_event_batches(at).unwrap().is_empty());
        service
            .ingest_event(
                "other:space-2",
                AutomationEventKind::ProjectFilesChanged,
                &target_two,
                None,
                at,
            )
            .unwrap();
        let runs = service.flush_event_batches(at).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].targets[0].target, target_two);
    }

    #[test]
    fn watcher_gaps_are_visible_as_target_scoped_missed_runs() {
        use chrono::{TimeZone, Utc};
        use komet_proto::automation::AutomationEventKind;

        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        service.upsert(event_definition("event-gap-1")).unwrap();
        let target = target();
        service
            .mark_event_gap(
                "gap:space-1:watch-4",
                AutomationEventKind::ProjectFilesChanged,
                &target,
                Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap(),
            )
            .unwrap();
        let runs = service.runs(Some("event-gap-1"), None);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, AutomationRunStatus::Missed);
        assert_eq!(runs[0].targets.len(), 1);
        assert_eq!(runs[0].targets[0].target, target);
        assert_eq!(runs[0].targets[0].status, AutomationTargetRunStatus::Missed);
        assert!(
            runs[0].targets[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("coverage"))
        );
        service
            .mark_event_gap(
                "gap:space-1:watch-4",
                AutomationEventKind::ProjectFilesChanged,
                &target,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(service.runs(Some("event-gap-1"), None).len(), 1);
    }

    #[test]
    fn event_batches_debounce_survive_reload_and_dispatch_only_the_matching_target() {
        use chrono::{TimeZone, Utc};
        use komet_proto::automation::AutomationEventKind;

        let dir = tempfile::tempdir().unwrap();
        let first_seen = Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap();
        let target = target();
        let service = AutomationService::open(dir.path()).unwrap();
        service.upsert(event_definition("event-1")).unwrap();
        service
            .ingest_event(
                "files:space-1:1",
                AutomationEventKind::ProjectFilesChanged,
                &target,
                None,
                first_seen,
            )
            .unwrap();
        service
            .ingest_event(
                "files:space-1:2",
                AutomationEventKind::ProjectFilesChanged,
                &target,
                None,
                first_seen + chrono::Duration::seconds(2),
            )
            .unwrap();
        drop(service);

        let reloaded = AutomationService::open(dir.path()).unwrap();
        assert!(
            reloaded
                .flush_event_batches(first_seen + chrono::Duration::seconds(6))
                .unwrap()
                .is_empty()
        );
        let runs = reloaded
            .flush_event_batches(first_seen + chrono::Duration::seconds(7))
            .unwrap();
        assert_eq!(runs.len(), 1, "the two file events coalesce into one run");
        assert_eq!(
            runs[0].targets.len(),
            1,
            "other configured projects must not run"
        );
        assert_eq!(runs[0].targets[0].target, target);
        assert_eq!(
            runs[0].targets[0].status,
            AutomationTargetRunStatus::Scheduled
        );

        // Re-delivery of a source event after restart cannot make another run.
        reloaded
            .ingest_event(
                "files:space-1:2",
                AutomationEventKind::ProjectFilesChanged,
                &target,
                None,
                first_seen + chrono::Duration::seconds(8),
            )
            .unwrap();
        assert!(
            reloaded
                .flush_event_batches(first_seen + chrono::Duration::seconds(20))
                .unwrap()
                .is_empty()
        );
        assert_eq!(reloaded.runs(Some("event-1"), None).len(), 1);
    }

    // -- 1. atomic create / update / delete ---------------------------------
    #[test]
    fn create_update_delete_round_trip_and_reject_stale_versions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AutomationStore::load(dir.path()).unwrap();

        let created = store.upsert(definition("a-1")).unwrap();
        assert_eq!(created.version, 1);

        // A stale edit must be refused, not applied.
        let mut stale = definition("a-1");
        stale.version = 1;
        stale.name = "Edited by a ghost".into();
        store.set_enabled("a-1", false).unwrap(); // bumps to v2
        assert_eq!(
            store.upsert(stale),
            Err(AutomationStoreError::VersionConflict { stored: 2 })
        );
        let fresh = store.get("a-1").unwrap();
        assert_eq!(fresh.name, "Daily review", "stale edit must not apply");

        let mut updated = fresh.clone();
        updated.name = "Renamed".into();
        let bumped = store.upsert(updated).unwrap();
        assert_eq!(bumped.version, 3, "update bumps the version");

        store.remove("missing").unwrap_err();
        store.remove("a-1").unwrap();
        assert!(store.automations().is_empty());
        assert!(
            store.runs(Some("a-1"), None).is_empty(),
            "removing a definition drops its run history too"
        );
    }

    // -- 2. versioned reload -------------------------------------------------
    #[test]
    fn persisted_state_reloads_through_a_new_store_instance() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AutomationStore::load(dir.path()).unwrap();
        store.upsert(definition("a-2")).unwrap();
        store.save().unwrap();

        let reloaded = AutomationStore::load(dir.path()).unwrap();
        assert_eq!(reloaded.get("a-2"), store.get("a-2"));
        assert_eq!(
            reloaded.get("a-2").unwrap().version,
            1,
            "on-disk version survives reload"
        );
    }

    // -- 3. duplicate occurrence idempotency ----------------------------------
    #[test]
    fn duplicate_requests_and_claims_are_idempotent_per_target() {
        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        service.upsert(definition("a-3")).unwrap();

        let recorded = service.request_run("a-3", "occurrence-1").unwrap();
        let RunRequestOutcome::Recorded(run) = &recorded else {
            panic!("first request records");
        };
        assert_eq!(run.status, AutomationRunStatus::Scheduled);
        assert_eq!(run.targets.len(), 1);

        // The same occurrence id must never fork a second run.
        match service.request_run("a-3", "occurrence-1").unwrap() {
            RunRequestOutcome::Existing(existing) => assert_eq!(existing.id, run.id),
            _ => panic!("a duplicate must return the existing run"),
        }
        assert_eq!(service.runs(Some("a-3"), None).len(), 1);

        // Target-space claim is also durable + idempotent.
        let claim = service
            .claim_target("a-3", "occurrence-1", &target())
            .unwrap();
        assert_eq!(
            claim,
            TargetClaim::Claimed,
            "first claim of a Scheduled row proceeds"
        );
        let second = service
            .claim_target("a-3", "occurrence-1", &target())
            .unwrap();
        assert_eq!(
            second,
            TargetClaim::AlreadyClaimed {
                run_id: run.id.clone(),
                status: AutomationTargetRunStatus::Running
            },
            "claiming the same (automation, occurrence, target) twice must stop the second dispatch"
        );

        // Durability of the claim: reopen through a fresh store, claim again.
        let mut reloaded = AutomationStore::load(dir.path()).unwrap();
        let after_reload = reloaded
            .claim_target("a-3", "occurrence-1", &target())
            .unwrap();
        assert!(
            matches!(
                after_reload,
                TargetClaim::AlreadyClaimed {
                    status: AutomationTargetRunStatus::Running,
                    ..
                } | TargetClaim::AlreadyClaimed {
                    status: AutomationTargetRunStatus::Interrupted,
                    ..
                }
            ),
            "the claim ledger must be durable across restart pre- and post-recovery: {after_reload:?}"
        );
    }

    // -- 4. pause persistence --------------------------------------------------
    #[test]
    fn pause_and_resume_persist_across_reload() {
        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        service.upsert(definition("a-4")).unwrap();
        service
            .request_run("a-4", "schedule:2030-01-01T10:00:00+00:00")
            .unwrap();

        let paused = service.set_enabled("a-4", false).unwrap();
        assert!(!paused.enabled);
        assert_eq!(paused.version, 2, "pause bumps the definition version");
        let cancelled = service.runs(Some("a-4"), None);
        assert_eq!(cancelled[0].status, AutomationRunStatus::Paused);
        assert_eq!(
            cancelled[0].targets[0].status,
            AutomationTargetRunStatus::Cancelled
        );

        let resumed_store = AutomationStore::load(dir.path()).unwrap();
        assert!(
            !resumed_store.get("a-4").unwrap().enabled,
            "a pause written before a restart must reflect after it"
        );

        let resumed = service.set_enabled("a-4", true).unwrap();
        assert!(resumed.enabled);
        assert_eq!(resumed.version, 3);
    }

    // -- 5. interrupted-run recovery --------------------------------------------
    #[test]
    fn midflight_runs_recover_to_interrupted_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AutomationStore::load(dir.path()).unwrap();
        store.upsert(definition("a-5")).unwrap();
        let target = target();

        let RunRequestOutcome::Recorded(run) =
            store.request_run("a-5", "occurrence-crash").unwrap()
        else {
            unreachable!()
        };
        store
            .claim_target("a-5", "occurrence-crash", &target)
            .unwrap();
        store
            .record_target(
                &run.id,
                &target,
                AutomationTargetRunStatus::Waiting,
                Some("chat-7".into()),
                Some("awaiting turn quiesce".into()),
            )
            .unwrap();
        // A second definition whose run was simply never dispatched stays.
        let RunRequestOutcome::Recorded(pending) =
            store.request_run("a-5", "occurrence-pending").unwrap()
        else {
            unreachable!()
        };
        store.save().unwrap();

        let reloaded = AutomationStore::load(dir.path()).unwrap();
        let recovered = reloaded.run(&run.id).unwrap();
        assert_eq!(recovered.status, AutomationRunStatus::Interrupted);
        assert!(
            recovered.finished_at.is_some(),
            "an interrupted run gets a finish stamp"
        );
        assert_eq!(
            recovered.targets[0].status,
            AutomationTargetRunStatus::Interrupted
        );
        assert_eq!(recovered.targets[0].chat_id, Some("chat-7".into()));

        let untouched = reloaded.run(&pending.id).unwrap();
        assert_eq!(
            untouched.status,
            AutomationRunStatus::Scheduled,
            "a never-dispatched scheduled record stays durable, not recovered"
        );
    }

    #[tokio::test]
    async fn wait_for_idle_blocks_until_active_target_settles() {
        let dir = tempfile::tempdir().unwrap();
        let service = std::sync::Arc::new(AutomationService::open(dir.path()).unwrap());
        service.upsert(definition("a-drain")).unwrap();
        let RunRequestOutcome::Recorded(run) =
            service.request_run("a-drain", "manual:drain").unwrap()
        else {
            unreachable!()
        };
        service
            .claim_target_exclusive("a-drain", "manual:drain", &target())
            .unwrap();

        let mut wait = {
            let service = service.clone();
            tokio::spawn(async move { service.wait_for_idle().await })
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut wait)
                .await
                .is_err()
        );
        assert!(
            service
                .runs(Some("a-drain"), None)
                .iter()
                .any(|run| run.status == AutomationRunStatus::Running)
        );

        service
            .settle_target(
                &run.id,
                &target(),
                AutomationTargetRunStatus::Succeeded,
                None,
                None,
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), wait)
            .await
            .expect("waiter wakes after the final target settles")
            .unwrap();
    }

    #[test]
    fn exclusive_claim_is_atomic_across_overlapping_occurrences() {
        let dir = tempfile::tempdir().unwrap();
        let service = std::sync::Arc::new(AutomationService::open(dir.path()).unwrap());
        service.upsert(definition("a-exclusive")).unwrap();
        service.request_run("a-exclusive", "occurrence-a").unwrap();
        service.request_run("a-exclusive", "occurrence-b").unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers = ["occurrence-a", "occurrence-b"].map(|source| {
            let service = service.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                service
                    .claim_target_exclusive("a-exclusive", source, &target())
                    .unwrap()
            })
        });
        barrier.wait();
        let claims = workers.map(|worker| worker.join().unwrap());

        assert_eq!(
            claims
                .iter()
                .filter(|claim| **claim == TargetClaim::Claimed)
                .count(),
            1,
            "only one occurrence can claim a target at a time"
        );
        assert_eq!(
            claims
                .iter()
                .filter(|claim| matches!(claim, TargetClaim::WaitingForActiveRun { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn missed_one_time_run_settles_only_unstarted_sibling_targets() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AutomationStore::load(dir.path()).unwrap();
        let second = AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-2".into(),
        };
        let mut automation = definition("a-partial-missed");
        automation.targets.push(second);
        store.upsert(automation).unwrap();
        let RunRequestOutcome::Recorded(run) = store
            .request_run("a-partial-missed", "schedule:2030-01-01T09:00:00+00:00")
            .unwrap()
        else {
            unreachable!()
        };
        store
            .claim_target(
                "a-partial-missed",
                "schedule:2030-01-01T09:00:00+00:00",
                &target(),
            )
            .unwrap();
        store.save().unwrap();

        let mut recovered = AutomationStore::load(dir.path()).unwrap();
        recovered
            .mark_missed("a-partial-missed", "schedule:2030-01-01T09:00:00+00:00")
            .unwrap();
        let settled = recovered.run(&run.id).unwrap();
        assert_eq!(
            settled.targets[0].status,
            AutomationTargetRunStatus::Interrupted
        );
        assert_eq!(settled.targets[1].status, AutomationTargetRunStatus::Missed);
        assert_eq!(settled.status, AutomationRunStatus::Interrupted);
        assert!(settled.finished_at.is_some());
        assert!(
            settled
                .targets
                .iter()
                .all(|row| row.status != AutomationTargetRunStatus::Scheduled)
        );
    }

    #[test]
    fn pausing_mixed_run_cancels_pending_siblings_and_settles_after_active_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AutomationStore::load(dir.path()).unwrap();
        let second = AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-2".into(),
        };
        let mut automation = definition("a-pause-mixed");
        automation.targets.push(second);
        store.upsert(automation).unwrap();
        let RunRequestOutcome::Recorded(run) =
            store.request_run("a-pause-mixed", "manual:1").unwrap()
        else {
            unreachable!()
        };
        store
            .claim_target("a-pause-mixed", "manual:1", &target())
            .unwrap();

        store.set_enabled("a-pause-mixed", false).unwrap();
        let paused = store.run(&run.id).unwrap();
        assert_eq!(paused.status, AutomationRunStatus::Running);
        assert_eq!(
            paused.targets[1].status,
            AutomationTargetRunStatus::Cancelled
        );

        let settled = store
            .settle_target(
                &run.id,
                &target(),
                AutomationTargetRunStatus::Succeeded,
                None,
                None,
            )
            .unwrap();
        assert_eq!(settled.status, AutomationRunStatus::Paused);
        assert!(settled.finished_at.is_some());
    }

    #[test]
    fn editing_targets_cancels_pending_rows_and_new_runs_use_new_target_set() {
        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        service.upsert(definition("a-edit-targets")).unwrap();
        let RunRequestOutcome::Recorded(old_run) = service
            .request_run("a-edit-targets", "schedule:2030-01-01T09:00:00+00:00")
            .unwrap()
        else {
            unreachable!()
        };

        let mut edited = service.get("a-edit-targets").unwrap();
        edited.targets.push(AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-2".into(),
        });
        service.upsert(edited).unwrap();

        let old_run = service.run(&old_run.id).unwrap();
        assert_eq!(old_run.status, AutomationRunStatus::Paused);
        assert_eq!(old_run.targets.len(), 1);
        assert_eq!(
            old_run.targets[0].status,
            AutomationTargetRunStatus::Cancelled
        );
        assert!(
            old_run.targets[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("definition changed")
        );

        let RunRequestOutcome::Recorded(new_run) = service
            .request_run("a-edit-targets", "manual:after-edit")
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(new_run.targets.len(), 2);
    }

    #[test]
    fn changing_composio_allowlist_cancels_pending_runs() {
        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        service.upsert(definition("a-edit-tools")).unwrap();
        let RunRequestOutcome::Recorded(old_run) = service
            .request_run("a-edit-tools", "schedule:2030-01-01T09:00:00+00:00")
            .unwrap()
        else {
            unreachable!()
        };

        let mut edited = service.get("a-edit-tools").unwrap();
        edited.allowed_composio_tools = vec!["GMAIL_SEARCH_EMAILS".into()];
        let updated = service.upsert(edited).unwrap();
        assert_eq!(updated.version, 2);

        let old_run = service.run(&old_run.id).unwrap();
        assert_eq!(old_run.status, AutomationRunStatus::Paused);
        assert!(
            old_run.targets[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("definition changed")
        );
    }

    #[test]
    fn changing_trigger_cancels_pending_occurrences_from_the_old_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        let mut initial = definition("a-edit-trigger");
        initial.trigger = komet_proto::automation::AutomationTrigger::Recurring {
            cadence: komet_proto::automation::RecurrenceCadence::EveryHours(1),
            timezone: "UTC".into(),
        };
        service.upsert(initial).unwrap();
        let RunRequestOutcome::Recorded(old_run) = service
            .request_run("a-edit-trigger", "schedule:2030-01-01T09:00:00+00:00")
            .unwrap()
        else {
            unreachable!()
        };

        let mut edited = service.get("a-edit-trigger").unwrap();
        edited.trigger = komet_proto::automation::AutomationTrigger::Once {
            at: chrono::Utc::now() + chrono::Duration::hours(1),
        };
        let expected_trigger = edited.trigger.clone();
        service.upsert(edited).unwrap();

        let old_run = service.run(&old_run.id).unwrap();
        assert_eq!(old_run.status, AutomationRunStatus::Paused);
        assert_eq!(
            old_run.targets[0].status,
            AutomationTargetRunStatus::Cancelled
        );
        assert_eq!(
            service.get("a-edit-trigger").unwrap().trigger,
            expected_trigger
        );
    }

    // -- 6. no secret fields ----------------------------------------------------
    #[test]
    fn stored_records_never_carry_secret_shaped_fields() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AutomationStore::load(dir.path()).unwrap();
        let mut automation = definition("a-6");
        automation.owner_environment_id = "remote-env".into();
        store.upsert(automation).unwrap();
        let RunRequestOutcome::Recorded(run) = store.request_run("a-6", "occ-1").unwrap() else {
            unreachable!()
        };
        let target = store.get("a-6").unwrap().targets[0].clone();
        store
            .record_target(
                &run.id,
                &target,
                AutomationTargetRunStatus::Failed,
                Some("chat-x".into()),
                Some("turn failed".into()),
            )
            .unwrap();
        store.save().unwrap();

        let bytes = std::fs::read_to_string(dir.path().join("automations.json")).unwrap();
        for needle in [
            "token",
            "credential",
            "bearer",
            "secret",
            "password",
            "api-key",
            "apiKey",
        ] {
            assert!(
                !bytes.to_lowercase().contains(needle),
                "automation store must never contain a `{needle}` field"
            );
        }
        let reloaded = AutomationStore::load(dir.path()).unwrap();
        assert!(reloaded.get("a-6").is_some());
    }

    // -- 7. validation failures leave the store untouched -------------------------
    #[test]
    fn invalid_definitions_are_never_partially_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AutomationStore::load(dir.path()).unwrap();
        let mut invalid = definition("a-bad");
        invalid.name = String::new();
        let before = store.automations().len();
        assert!(store.upsert(invalid).is_err());
        assert_eq!(
            store.automations().len(),
            before,
            "a refused definition must not appear"
        );
        // Invalid JSON on disk is an honest load error, never an empty store.
        std::fs::write(dir.path().join("automations.json"), b"{\"v\":0}").unwrap();
        assert!(AutomationStore::load(dir.path()).is_err());
        std::fs::write(dir.path().join("automations.json"), b"not json").unwrap();
        assert!(AutomationStore::load(dir.path()).is_err());
    }

    // -- 8. per-target outcomes; watch beacon -----------------------------------
    #[tokio::test]
    async fn per_target_outcomes_write_independently_and_watch_beacon_moves() {
        let dir = tempfile::tempdir().unwrap();
        let service = AutomationService::open(dir.path()).unwrap();
        let second = AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-2".into(),
        };
        let mut automation = definition("a-8");
        automation.targets.push(second);
        service.upsert(automation).unwrap();

        let RunRequestOutcome::Recorded(run) = service.request_run("a-8", "occ-8").unwrap() else {
            unreachable!()
        };
        assert_eq!(run.targets.len(), 2);

        let mut rx = service.watch_runs();
        assert!(rx.has_changed().is_ok(), "watch channel is live");

        service
            .record_target(
                &run.id,
                &run.targets[0].target,
                AutomationTargetRunStatus::Succeeded,
                Some("chat-ok".into()),
                None,
            )
            .unwrap();
        service
            .record_target(
                &run.id,
                &run.targets[1].target,
                AutomationTargetRunStatus::Unavailable,
                None,
                None,
            )
            .unwrap();
        service
            .set_run_status(
                &run.id,
                AutomationRunStatus::Succeeded,
                Some(chrono::Utc::now()),
            )
            .unwrap();

        let run = service.run(&run.id).unwrap();
        assert_eq!(run.targets[0].status, AutomationTargetRunStatus::Succeeded);
        assert_eq!(
            run.targets[1].status,
            AutomationTargetRunStatus::Unavailable
        );
        assert_eq!(run.status, AutomationRunStatus::Succeeded);

        let snapshot = rx.borrow_and_update().clone();
        assert!(
            snapshot.iter().any(|r| r.targets.len() == 2),
            "watch subscribers see the combined per-target snapshot"
        );
    }
}
