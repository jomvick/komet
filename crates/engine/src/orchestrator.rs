//! Engine-side validation and durable state for planner/executor runs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use komet_proto::{
    OrchestratorConfig, OrchestratorPlan, OrchestratorRoleConfig, OrchestratorStatus,
    OrchestratorTask, SandboxLevel,
};
use serde::{Deserialize, Serialize};

const MAX_PLAN_BYTES: usize = 64 * 1024;
const MAX_TASKS: usize = 8;
const MAX_TASK_TEXT_CHARS: usize = 10_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn permission_rank(level: SandboxLevel) -> u8 {
    match level {
        SandboxLevel::ReadOnly => 0,
        SandboxLevel::WorkspaceWrite => 1,
        SandboxLevel::DangerFullAccess => 2,
    }
}

pub fn permission_within(requested: SandboxLevel, active: SandboxLevel) -> bool {
    permission_rank(requested) <= permission_rank(active)
}

pub fn restrictive_permission(left: SandboxLevel, right: SandboxLevel) -> SandboxLevel {
    if permission_rank(left) <= permission_rank(right) {
        left
    } else {
        right
    }
}

/// Parse and validate planner JSON before any child worktree is created.
pub fn parse_plan(json: &str, active_permission: SandboxLevel) -> Result<OrchestratorPlan, String> {
    if json.len() > MAX_PLAN_BYTES {
        return Err(format!("planner response exceeds {MAX_PLAN_BYTES} bytes"));
    }
    let plan: OrchestratorPlan = serde_json::from_str(json)
        .map_err(|error| format!("planner returned invalid plan JSON: {error}"))?;
    validate_plan(&plan, active_permission)?;
    Ok(plan)
}

pub fn validate_plan(
    plan: &OrchestratorPlan,
    active_permission: SandboxLevel,
) -> Result<(), String> {
    if plan.tasks.is_empty() || plan.tasks.len() > MAX_TASKS {
        return Err(format!("plan must contain 1 to {MAX_TASKS} tasks"));
    }
    let mut ids = HashSet::new();
    for task in &plan.tasks {
        if task.id.is_empty()
            || task.id.len() > 64
            || !task
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err(format!("invalid task id {:?}", task.id));
        }
        if !ids.insert(task.id.as_str()) {
            return Err(format!("duplicate task id {:?}", task.id));
        }
        if task.objective.trim().is_empty() || task.objective.chars().count() > MAX_TASK_TEXT_CHARS
        {
            return Err(format!(
                "task {} has an empty or oversized objective",
                task.id
            ));
        }
        if task.acceptance_criteria.is_empty()
            || task
                .acceptance_criteria
                .iter()
                .any(|criterion| criterion.trim().is_empty() || criterion.chars().count() > 2_000)
        {
            return Err(format!(
                "task {} needs bounded acceptance criteria",
                task.id
            ));
        }
        if task.context.iter().any(|item| item.chars().count() > 2_000) || task.context.len() > 16 {
            return Err(format!("task {} has oversized context", task.id));
        }
        if !permission_within(task.requested_permission, active_permission) {
            return Err(format!(
                "task {} requests {:?}, above the active {:?} permission",
                task.id, task.requested_permission, active_permission
            ));
        }
    }

    let mut indegree: HashMap<&str, usize> = plan
        .tasks
        .iter()
        .map(|task| (task.id.as_str(), 0))
        .collect();
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for task in &plan.tasks {
        let mut dependencies = HashSet::new();
        for dependency in &task.dependencies {
            if dependency == &task.id || !ids.contains(dependency.as_str()) {
                return Err(format!(
                    "task {} has unknown or self dependency {dependency:?}",
                    task.id
                ));
            }
            if dependencies.insert(dependency.as_str()) {
                *indegree
                    .get_mut(task.id.as_str())
                    .expect("task id was indexed") += 1;
                children
                    .entry(dependency)
                    .or_default()
                    .push(task.id.as_str());
            }
        }
    }
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter_map(|(id, degree)| (*degree == 0).then_some(*id))
        .collect();
    let mut visited = 0;
    while let Some(id) = ready.pop() {
        visited += 1;
        for child in children.get(id).into_iter().flatten() {
            let degree = indegree.get_mut(child).expect("child id was indexed");
            *degree -= 1;
            if *degree == 0 {
                ready.push(child);
            }
        }
    }
    if visited != plan.tasks.len() {
        return Err("plan dependencies contain a cycle".into());
    }
    Ok(())
}

/// Group validated plan tasks into ordered execution phases (waves).
/// Tasks in the same wave have no unfinished dependencies and may run in
/// parallel; later waves wait for all prior waves to succeed. Preserves the
/// planner's relative order within each wave.
pub fn execution_waves(plan: &OrchestratorPlan) -> Result<Vec<Vec<OrchestratorTask>>, String> {
    let ids: HashSet<&str> = plan.tasks.iter().map(|t| t.id.as_str()).collect();
    let mut remaining: Vec<&OrchestratorTask> = plan.tasks.iter().collect();
    let mut completed: HashSet<&str> = HashSet::new();
    let mut waves: Vec<Vec<OrchestratorTask>> = Vec::new();

    while !remaining.is_empty() {
        let mut wave: Vec<OrchestratorTask> = Vec::new();
        let mut next_remaining: Vec<&OrchestratorTask> = Vec::new();
        for task in remaining {
            if let Some(unknown) = task
                .dependencies
                .iter()
                .find(|dep| !ids.contains(dep.as_str()))
            {
                return Err(format!(
                    "task {} has unknown dependency {unknown:?}",
                    task.id
                ));
            }
            if task
                .dependencies
                .iter()
                .all(|dep| completed.contains(dep.as_str()))
            {
                wave.push(task.clone());
            } else {
                next_remaining.push(task);
            }
        }
        if wave.is_empty() {
            return Err("plan dependencies contain a cycle".into());
        }
        for task in &wave {
            completed.insert(
                plan.tasks
                    .iter()
                    .find(|t| t.id == task.id)
                    .expect("wave task comes from plan")
                    .id
                    .as_str(),
            );
        }
        waves.push(wave);
        remaining = next_remaining;
    }

    Ok(waves)
}

/// Preserve the task objective and acceptance contract while bounding carried run memory.
pub fn task_prompt(task: &OrchestratorTask, prior_results: &[(String, String)]) -> String {
    let mut prompt = format!("Task {}\n{}\n", task.id, task.objective);
    if !task.context.is_empty() {
        prompt.push_str("Task context:\n");
        for item in &task.context {
            prompt.push_str("- ");
            prompt.push_str(item);
            prompt.push('\n');
        }
    }
    if !prior_results.is_empty() {
        prompt.push_str("Relevant completed task results:\n");
        for (id, summary) in prior_results.iter().take(8) {
            prompt.push_str("- ");
            prompt.push_str(id);
            prompt.push_str(": ");
            prompt.push_str(&summary.chars().take(1_000).collect::<String>());
            prompt.push('\n');
        }
    }
    prompt.push_str("Acceptance criteria:\n");
    for criterion in &task.acceptance_criteria {
        prompt.push_str("- ");
        prompt.push_str(criterion);
        prompt.push('\n');
    }
    prompt.push_str("Report a concise result and any files changed. Do not run commands outside the task scope.");
    prompt.chars().take(11_900).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorRun {
    pub config: OrchestratorConfig,
    pub status: OrchestratorStatus,
    pub prompt: String,
    #[serde(default)]
    pub message_id: String,
    #[serde(default)]
    pub tokens_used: u64,
}

#[derive(Clone)]
pub struct OrchestratorStore {
    path: PathBuf,
    runs: std::sync::Arc<Mutex<HashMap<String, OrchestratorRun>>>,
}

impl OrchestratorStore {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        let path = data_dir.join("orchestrator-runs.json");
        let runs = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                format!("orchestrator state {} is corrupt: {error}", path.display())
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => {
                return Err(format!(
                    "read orchestrator state {}: {error}",
                    path.display()
                ));
            }
        };
        Ok(Self {
            path,
            runs: std::sync::Arc::new(Mutex::new(runs)),
        })
    }

    pub fn get(&self, run_id: &str) -> Option<OrchestratorRun> {
        lock(&self.runs).get(run_id).cloned()
    }

    pub fn by_message(&self, message_id: &str) -> Option<OrchestratorRun> {
        lock(&self.runs)
            .values()
            .find(|run| run.message_id == message_id)
            .cloned()
    }

    pub fn put(&self, run_id: String, run: OrchestratorRun) -> Result<(), String> {
        let mut runs = lock(&self.runs);
        let mut next = runs.clone();
        next.insert(run_id, run);
        let bytes = serde_json::to_vec(&next).map_err(|error| error.to_string())?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, bytes).map_err(|error| error.to_string())?;
        std::fs::rename(temp, &self.path).map_err(|error| error.to_string())?;
        *runs = next;
        Ok(())
    }

    /// Atomically mutate a stored run under the store lock so concurrent
    /// executors in the same wave never clobber sibling task updates.
    pub fn update<F, R>(&self, run_id: &str, f: F) -> Result<Option<R>, String>
    where
        F: FnOnce(&mut OrchestratorRun) -> R,
    {
        let mut runs = lock(&self.runs);
        let Some(mut next_run) = runs.get(run_id).cloned() else {
            return Ok(None);
        };
        let result = f(&mut next_run);
        let mut next = runs.clone();
        next.insert(run_id.to_string(), next_run);
        let bytes = serde_json::to_vec(&next).map_err(|error| error.to_string())?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, bytes).map_err(|error| error.to_string())?;
        std::fs::rename(temp, &self.path).map_err(|error| error.to_string())?;
        *runs = next;
        Ok(Some(result))
    }
}

/// Planner/executor role validation against the live registry is performed by the RPC boundary.
pub fn role_label(role: &OrchestratorRoleConfig) -> String {
    format!("{} / {}", role.harness.as_str(), role.model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, deps: &[&str], permission: SandboxLevel) -> OrchestratorTask {
        OrchestratorTask {
            id: id.into(),
            objective: "do the thing".into(),
            dependencies: deps.iter().map(|d| d.to_string()).collect(),
            context: Vec::new(),
            requested_permission: permission,
            acceptance_criteria: vec!["it works".into()],
        }
    }

    fn plan(tasks: Vec<OrchestratorTask>) -> OrchestratorPlan {
        OrchestratorPlan { tasks }
    }

    #[test]
    fn valid_plan_is_accepted() {
        let plan = plan(vec![
            task("a", &[], SandboxLevel::WorkspaceWrite),
            task("b", &["a"], SandboxLevel::ReadOnly),
        ]);
        validate_plan(&plan, SandboxLevel::WorkspaceWrite).expect("valid plan");
    }

    #[test]
    fn empty_plan_and_too_many_tasks_are_rejected() {
        assert!(validate_plan(&plan(vec![]), SandboxLevel::WorkspaceWrite).is_err());
        let many = (0..=MAX_TASKS)
            .map(|i| task(&format!("t{i}"), &[], SandboxLevel::ReadOnly))
            .collect();
        assert!(validate_plan(&plan(many), SandboxLevel::WorkspaceWrite).is_err());
    }

    #[test]
    fn unknown_and_cyclic_dependencies_are_rejected() {
        let unknown = plan(vec![task("a", &["missing"], SandboxLevel::ReadOnly)]);
        assert!(validate_plan(&unknown, SandboxLevel::WorkspaceWrite).is_err());
        let cyclic = plan(vec![
            task("a", &["b"], SandboxLevel::ReadOnly),
            task("b", &["a"], SandboxLevel::ReadOnly),
        ]);
        assert!(validate_plan(&cyclic, SandboxLevel::WorkspaceWrite).is_err());
    }

    #[test]
    fn duplicate_task_ids_and_bad_ids_are_rejected() {
        let dup = plan(vec![
            task("a", &[], SandboxLevel::ReadOnly),
            task("a", &[], SandboxLevel::ReadOnly),
        ]);
        assert!(validate_plan(&dup, SandboxLevel::WorkspaceWrite).is_err());
        let bad = plan(vec![task("has space", &[], SandboxLevel::ReadOnly)]);
        assert!(validate_plan(&bad, SandboxLevel::WorkspaceWrite).is_err());
    }

    #[test]
    fn task_above_active_permission_is_rejected() {
        let plan = plan(vec![task("a", &[], SandboxLevel::DangerFullAccess)]);
        let err = validate_plan(&plan, SandboxLevel::ReadOnly).expect_err("above ceiling");
        assert!(err.contains("above the active"), "{err}");
    }

    #[test]
    fn permission_helpers_keep_the_restrictive_level() {
        assert!(permission_within(
            SandboxLevel::ReadOnly,
            SandboxLevel::WorkspaceWrite
        ));
        assert!(!permission_within(
            SandboxLevel::DangerFullAccess,
            SandboxLevel::WorkspaceWrite
        ));
        assert_eq!(
            restrictive_permission(SandboxLevel::DangerFullAccess, SandboxLevel::ReadOnly),
            SandboxLevel::ReadOnly
        );
    }

    #[test]
    fn invalid_json_is_rejected_before_dispatch() {
        let err = parse_plan("{not json", SandboxLevel::WorkspaceWrite).expect_err("bad json");
        assert!(err.contains("invalid plan JSON"), "{err}");
        let oversized = "x".repeat(MAX_PLAN_BYTES + 1);
        assert!(parse_plan(&oversized, SandboxLevel::WorkspaceWrite).is_err());
    }
}
