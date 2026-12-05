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
    Automation, AutomationRun, AutomationRunStatus, AutomationTarget, AutomationTargetRun,
    AutomationTargetRunStatus, AutomationValidationError,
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
}

#[derive(Debug, Clone)]
pub struct AutomationStore {
    path: PathBuf,
    automations: Vec<Automation>,
    runs: Vec<AutomationRun>,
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
    /// Some other dispatch — possibly from a process that is gone — already
    /// claimed this target; it must not run again.
    AlreadyClaimed {
        run_id: String,
        status: AutomationTargetRunStatus,
    },
}

impl AutomationStore {
    /// An empty store for a data dir whose file could not be read. Callers must
    /// keep it read-only (as [`crate::environments::EnvironmentStore`]).
    pub fn empty(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(FILE_NAME),
            automations: Vec::new(),
            runs: Vec::new(),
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
        })
    }

    /// Atomic write: private temp file + rename. A half-written file can never
    /// be renamed into place.
    pub fn save(&self) -> Result<(), std::io::Error> {
        let body = FileBody {
            v: FILE_VERSION,
            automations: self.automations.clone(),
            runs: self.runs.clone(),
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
            let updated = Automation {
                version: existing.version + 1,
                ..automation
            };
            let idx = self
                .automations
                .iter()
                .position(|a| a.id == updated.id)
                .expect("existing automation");
            self.automations[idx] = updated.clone();
            Ok(updated)
        } else {
            if automation.version != 1 {
                return Err(AutomationStoreError::VersionConflict { stored: 0 });
            }
            if self.automations.len() >= AUTOMATION_LIMIT {
                return Err(AutomationStoreError::TooManyDefinitions);
            }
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
        existing.enabled = enabled;
        existing.version += 1;
        Ok(existing.clone())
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
        let row_status = || -> Option<AutomationTargetRunStatus> {
            self.runs
                .iter()
                .find(|run| run.id == run_id)
                .and_then(|run| {
                    run.targets
                        .iter()
                        .find(|row| row.target == *target)
                        .map(|row| row.status)
                })
        };
        let current = row_status().ok_or(AutomationStoreError::NotFound)?;
        if current != AutomationTargetRunStatus::Scheduled {
            return Ok(TargetClaim::AlreadyClaimed {
                run_id,
                status: current,
            });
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
    AutomationRun {
        id: crate::new_id(),
        automation_id: automation.id.clone(),
        source_id: source_id.to_string(),
        started_at: chrono::Utc::now(),
        finished_at: None,
        status: AutomationRunStatus::Scheduled,
        targets: automation
            .targets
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

fn recover_interrupted(run: &mut AutomationRun, recovered_at: chrono::DateTime<chrono::Utc>) {
    let mut touched = false;
    for row in &mut run.targets {
        if matches!(
            row.status,
            AutomationTargetRunStatus::Running | AutomationTargetRunStatus::Waiting
        ) {
            row.status = AutomationTargetRunStatus::Interrupted;
            row.detail = Some("interrupted: engine restarted mid-run".into());
            touched = true;
        }
    }
    if touched
        || matches!(
            run.status,
            AutomationRunStatus::Running | AutomationRunStatus::Waiting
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

    pub fn claim_target(
        &self,
        automation_id: &str,
        source_id: &str,
        target: &AutomationTarget,
    ) -> Result<TargetClaim, AutomationStoreError> {
        self.with_store(|store| store.claim_target(automation_id, source_id, target))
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
            targets: vec![AutomationTarget {
                environment_id: "local".into(),
                space_id: "space-1".into(),
            }],
            trigger: AutomationTrigger::Once {
                at: chrono::Utc::now() + chrono::Duration::hours(1),
            },
            enabled: true,
            mode: Default::default(),
        }
    }

    fn target() -> AutomationTarget {
        AutomationTarget {
            environment_id: "local".into(),
            space_id: "space-1".into(),
        }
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

        let paused = service.set_enabled("a-4", false).unwrap();
        assert!(!paused.enabled);
        assert_eq!(paused.version, 2, "pause bumps the definition version");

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
